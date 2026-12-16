//! One-shot clipboard batches. No sync manifest, tombstones or source paths on wire.
use crate::protocol::{Envelope, MessageType};
use crate::{
    err,
    filesync::{is_windows_reserved_name, name_conflict_key, validate_rel_path},
    sync::hash_bytes,
    Result,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const LIMIT: usize = 32 * 1024 * 1024;
pub const CHUNK: usize = 128 * 1024;
const MAX_ITEMS: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub size: usize,
    pub directory: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub items: Vec<Item>,
    pub image: bool,
    pub digest: String,
}

impl Manifest {
    pub fn validate(&self) -> Result<usize> {
        if self.items.is_empty()
            || self.items.len() > MAX_ITEMS
            || self.digest.len() != 64
            || (self.image
                && (self.items.len() != 1
                    || self.items[0].name != "Screenshot.png"
                    || self.items[0].directory))
        {
            return Err(err("Invalid clipboard manifest"));
        }
        let mut names = HashMap::new();
        let mut total = 0;
        for item in &self.items {
            let path = &item.name;
            if path.len() > 1024
                || !validate_rel_path(path)
                || is_windows_reserved_name(path)
                || path.contains([':', '*', '?', '"', '<', '>', '|'])
                || path.chars().any(char::is_control)
                || path.split('/').any(|s| s.ends_with([' ', '.']))
                || path.split('/').count() > 32
                || (item.directory && item.size != 0)
                || item.size > LIMIT - total
            {
                return Err(err("Unsupported name or batch over 32 MiB"));
            }
            if let Some((parent, _)) = path.rsplit_once('/') {
                if names.get(&name_conflict_key(parent)) != Some(&true) {
                    return Err(err("Missing directory"));
                }
            }
            if names
                .insert(name_conflict_key(path), item.directory)
                .is_some()
            {
                return Err(err("Duplicate clipboard name"));
            }
            total += item.size;
        }
        Ok(total)
    }
}

#[derive(Debug)]
pub struct Batch {
    pub manifest: Manifest,
    bytes: Vec<u8>,
}
impl Batch {
    pub fn files(paths: &[PathBuf]) -> Result<Self> {
        let mut batch = Self {
            manifest: Manifest {
                items: vec![],
                image: false,
                digest: String::new(),
            },
            bytes: vec![],
        };
        for path in paths {
            batch.add(path, "", 0)?;
        }
        batch.manifest.digest = hash_bytes(&batch.bytes);
        batch.manifest.validate()?;
        Ok(batch)
    }
    fn add(&mut self, path: &Path, parent: &str, depth: usize) -> Result<()> {
        if depth >= 32 || self.manifest.items.len() >= MAX_ITEMS {
            return Err(err("At most 256 entries and 32 levels"));
        }
        let leaf = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| err("Unsupported filename"))?;
        let name = format!("{parent}{leaf}");
        let meta = fs::symlink_metadata(path)?;
        #[cfg(windows)]
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
            return Err(err("Reparse points are unsupported"));
        }
        if meta.is_dir() {
            self.manifest.items.push(Item {
                name: name.clone(),
                size: 0,
                directory: true,
            });
            for child in fs::read_dir(path)? {
                self.add(&child?.path(), &format!("{name}/"), depth + 1)?;
            }
        } else if meta.is_file() {
            let remaining = LIMIT - self.bytes.len();
            if meta.len() > remaining as u64 {
                return Err(err("Batch exceeds 32 MiB"));
            }
            let size = fs::File::open(path)?
                .take(remaining as u64 + 1)
                .read_to_end(&mut self.bytes)?;
            if size as u64 != meta.len() {
                return Err(err("File changed while reading"));
            }
            self.manifest.items.push(Item {
                name,
                size,
                directory: false,
            });
        } else {
            return Err(err("Links and special files are unsupported"));
        }
        Ok(())
    }
    pub fn image(bytes: Vec<u8>) -> Result<Self> {
        let manifest = Manifest {
            items: vec![Item {
                name: "Screenshot.png".into(),
                size: bytes.len(),
                directory: false,
            }],
            image: true,
            digest: hash_bytes(&bytes),
        };
        manifest.validate()?;
        Ok(Self { manifest, bytes })
    }
    pub fn receive(manifest: Manifest) -> Result<Self> {
        manifest.validate()?;
        Ok(Self {
            manifest,
            bytes: Vec::new(),
        })
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn chunk_frame(&self, origin: &str, id: u64, offset: usize) -> Result<Envelope> {
        if offset >= self.bytes.len() {
            return Err(err("Out of range handoff offset"));
        }
        let mut env = Envelope::hello(origin, id, crate::now_ms());
        env.msg_type = MessageType::HandoffChunk;
        env.offset = Some(offset as u64);
        env.data = Some(B64.encode(&self.bytes[offset..(offset + CHUNK).min(self.bytes.len())]));
        Ok(env)
    }
    pub fn apply_chunk(&mut self, env: &Envelope) -> Result<()> {
        if env.msg_type != MessageType::HandoffChunk {
            return Err(err("Not a clipboard chunk"));
        }
        let data = env
            .data
            .as_deref()
            .filter(|d| d.len() <= CHUNK * 2)
            .ok_or_else(|| err("Invalid chunk size"))?;
        let offset = env
            .offset
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| err("Invalid chunk offset"))?;
        let bytes = B64
            .decode(data)
            .map_err(|_| err("Invalid clipboard data"))?;
        self.push(offset, &bytes)
    }
    pub fn push(&mut self, offset: usize, chunk: &[u8]) -> Result<()> {
        if chunk.is_empty()
            || chunk.len() > CHUNK
            || offset != self.bytes.len()
            || offset + chunk.len() > LIMIT
        {
            return Err(err("Unexpected clipboard chunk"));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }
    pub fn save(&self, inbox: &Path) -> Result<Vec<PathBuf>> {
        if self.manifest.validate()? != self.bytes.len()
            || hash_bytes(&self.bytes) != self.manifest.digest
        {
            return Err(err("Incomplete clipboard batch"));
        }
        fs::create_dir_all(inbox)?;
        let root = inbox.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root)?;
        let result = self.write_to(&root);
        if result.is_err() {
            let _ = fs::remove_dir_all(&root);
        }
        result
    }
    fn write_to(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut roots = vec![];
        let mut offset = 0;
        for item in &self.manifest.items {
            let dest = root.join(&item.name);
            if item.directory {
                fs::create_dir(&dest)?;
            } else {
                let mut file = fs::File::create_new(&dest)?;
                file.write_all(&self.bytes[offset..offset + item.size])?;
                file.sync_all()?;
                offset += item.size;
            }
            if !item.name.contains('/') {
                roots.push(dest);
            }
        }
        Ok(roots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_tree_twice_without_overwriting_or_propagating_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("设计");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("a"), vec![7; CHUNK + 17]).unwrap();
        let second = tmp.path().join("b");
        fs::write(&second, []).unwrap();
        let batch = Batch::files(&[root.clone(), second]).unwrap();
        let mut rx = Batch::receive(batch.manifest.clone()).unwrap();
        for chunk in batch.bytes().chunks(CHUNK) {
            rx.push(rx.bytes().len(), chunk).unwrap();
        }
        let inbox = tmp.path().join("inbox");
        let files = rx.save(&inbox).unwrap();
        assert_ne!(files, rx.save(&inbox).unwrap());
        fs::remove_dir_all(root).unwrap();
        assert_eq!(fs::read(files[0].join("a")).unwrap(), vec![7; CHUNK + 17]);
        assert!(files[0].join("empty").is_dir() && files[1].is_file());
    }
    #[test]
    fn reject_partial_wrong_offset_bad_digest_and_unsafe_names() {
        let tmp = tempfile::tempdir().unwrap();
        let mut batch = Batch::image(vec![1, 2]).unwrap();
        let mut rx = Batch::receive(batch.manifest.clone()).unwrap();
        assert!(rx.push(1, &[2]).is_err());
        assert!(rx.save(tmp.path()).is_err());
        rx.push(0, &[2, 1]).unwrap();
        assert!(rx.save(tmp.path()).is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        batch.manifest.image = false;
        for name in [
            "../outside",
            "C:/abc",
            "a:b",
            "/root",
            "CON.txt",
            "x.",
            "missing/leaf",
        ] {
            batch.manifest.items[0].name = name.into();
            assert!(batch.manifest.validate().is_err());
        }
        batch.manifest.items[0].name = "A".into();
        batch.manifest.items.push(Item {
            name: "a".into(),
            size: 0,
            directory: false,
        });
        assert!(batch.manifest.validate().is_err());
    }
}
