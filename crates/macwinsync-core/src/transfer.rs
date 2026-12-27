//! One authenticated transfer at a time. Never transmit a source path.
use crate::filesync::{hash_file, is_windows_reserved_name, validate_rel_path};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
const LIMIT: u64 = 8 * 1024 * 1024 * 1024;
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct Offer {
    pub name: String,
    pub bytes: u64,
    pub hash: String,
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
pub fn regular(path: &Path) -> io::Result<u64> {
    let m = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(invalid());
        }
    }
    if !m.is_file() {
        return Err(invalid());
    }
    Ok(m.len())
}
impl Offer {
    pub fn at(path: &Path) -> io::Result<Self> {
        let bytes = regular(path)?;
        if bytes > LIMIT {
            return Err(invalid());
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?
            .to_string();
        let hash = hash_file(path).map_err(io::Error::other)?;
        let offer = Self { name, bytes, hash };
        offer.validate()?;
        Ok(offer)
    }
    fn validate(&self) -> io::Result<()> {
        let n = &self.name;
        if self.bytes > LIMIT
            || self.hash.len() != 64
            || !self.hash.bytes().all(|b| b.is_ascii_hexdigit())
            || n.len() > 200
            || !validate_rel_path(n)
            || is_windows_reserved_name(n)
            || n.contains(['/', ':', '*', '?', '"', '<', '>', '|'])
            || n.starts_with('.')
            || n.ends_with(['.', ' '])
            || n.chars().any(|c| {
                c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}
pub fn header(out: &mut impl Write, items: &[Offer]) -> io::Result<()> {
    let data = serde_json::to_vec(items)?;
    if data.len() > 32768 {
        return Err(invalid());
    }
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(&data)?;
    out.flush()
}
pub fn offers(input: &mut impl Read) -> io::Result<Vec<Offer>> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 32768 {
        return Err(invalid());
    }
    let mut data = vec![0; n];
    input.read_exact(&mut data)?;
    let list: Vec<Offer> = serde_json::from_slice(&data)?;
    if !(1..=32).contains(&list.len()) {
        return Err(invalid());
    }
    let mut total = 0;
    for item in &list {
        item.validate()?;
        total += item.bytes;
        if total > LIMIT {
            return Err(invalid());
        }
    }
    Ok(list)
}
pub fn pump(
    r: &mut impl Read,
    w: &mut impl Write,
    mut left: u64,
    valid: impl Fn() -> bool,
) -> io::Result<()> {
    let mut buf = vec![0; 128 * 1024];
    while left > 0 {
        if !valid() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let n = left.min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..n])?;
        w.write_all(&buf[..n])?;
        left -= n as u64;
    }
    w.flush()
}
pub fn send(
    s: &mut (impl Read + Write),
    file: &Path,
    item: &Offer,
    valid: impl Fn() -> bool,
) -> io::Result<()> {
    let mut offset = [0; 8];
    s.read_exact(&mut offset)?;
    let offset = u64::from_be_bytes(offset);
    if offset > item.bytes || regular(file)? != item.bytes {
        return Err(invalid());
    }
    let mut src = File::open(file)?;
    src.seek(SeekFrom::Start(offset))?;
    pump(&mut src, s, item.bytes - offset, valid)
}
/// Keep partial data in an application-owned directory, never in the sync tree.
/// The caller serializes access. Hard-link publication atomically refuses collisions.
pub fn receive(
    s: &mut (impl Read + Write),
    dir: &Path,
    item: &Offer,
    valid: impl Fn() -> bool,
) -> io::Result<PathBuf> {
    item.validate()?;
    fs::create_dir_all(dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    let temp = dir.join(format!(".{}.part", item.hash));
    let (mut dst, offset) = match OpenOptions::new().write(true).create_new(true).open(&temp) {
        Ok(f) => (f, 0),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let offset = regular(&temp)?;
            if offset > item.bytes {
                return Err(invalid());
            }
            let f = OpenOptions::new().append(true).open(&temp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if f.metadata()?.nlink() != 1 {
                    return Err(invalid());
                }
            }
            (f, offset)
        }
        Err(e) => return Err(e),
    };
    s.write_all(&offset.to_be_bytes())?;
    s.flush()?;
    pump(s, &mut dst, item.bytes - offset, &valid)?;
    dst.sync_all()?;
    drop(dst);
    if regular(&temp)? != item.bytes || hash_file(&temp).map_err(io::Error::other)? != item.hash {
        fs::remove_file(temp)?;
        return Err(invalid());
    }
    if !valid() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    for i in 0..1000 {
        let path = if i == 0 {
            dir.join(&item.name)
        } else {
            dir.join(format!("({i}) {}", item.name))
        };
        match fs::hard_link(&temp, &path) {
            Ok(()) => {
                fs::remove_file(temp)?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Duplex {
        r: io::Cursor<Vec<u8>>,
        w: Vec<u8>,
    }
    impl Read for Duplex {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.r.read(b)
        }
    }
    impl Write for Duplex {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.w.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn stream(b: &[u8]) -> Duplex {
        Duplex {
            r: io::Cursor::new(b.to_vec()),
            w: vec![],
        }
    }
    #[test]
    fn resume_and_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("sample.txt");
        let bytes = vec![17; 350000];
        fs::write(&src, &bytes).unwrap();
        let item = Offer::at(&src).unwrap();
        assert!(receive(&mut stream(&bytes[..140000]), tmp.path(), &item, || true).is_err());
        let mut sender = stream(&131072u64.to_be_bytes());
        send(&mut sender, &src, &item, || true).unwrap();
        let mut s = stream(&sender.w);
        let dst = receive(&mut s, tmp.path(), &item, || true).unwrap();
        assert_eq!(s.w, 131072u64.to_be_bytes());
        assert_ne!(src, dst);
        assert_eq!(fs::read(dst).unwrap(), bytes);
    }
    #[test]
    fn reject_unsafe_names_hash_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut offer = Offer {
            name: "a".into(),
            bytes: 3,
            hash: "0".repeat(64),
        };
        assert!(receive(&mut stream(b"abc"), tmp.path(), &offer, || true).is_err());
        assert!(!tmp.path().join("a").exists());
        assert!(pump(&mut &b"abc"[..], &mut Vec::new(), 3, || false).is_err());
        for name in [
            "../a",
            "x/y",
            "CON",
            "C:\\a",
            "n:stream",
            "foo.",
            ".profile",
            "a\u{202e}b",
        ] {
            offer.name = name.into();
            let mut buf = vec![];
            header(&mut buf, &[offer.clone()]).unwrap();
            assert!(offers(&mut &buf[..]).is_err(), "{name}");
        }
    }
}
