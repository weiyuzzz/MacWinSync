//! File sync engine (v0.2): manifest scan/diff, tombstones, incoming
//! transfers. Pure logic plus the small filesystem operations it owns
//! (scan, hash, atomic commit, delete) — no sockets, no clipboard.
//! The desktop app drives it from a scanner thread (local changes),
//! the per-connection readers (remote envelopes), and the sender
//! worker (outgoing envelopes).
//!
//! Rules, in short:
//! - A file is identified by its path relative to the sync folder.
//! - Last-write-wins by mtime: a newer copy replaces an older one;
//!   an older copy arriving late is dropped, never resurrected.
//! - Deletes are tombstones (path -> deletion ms), persisted in the
//!   store, so a delete survives the peer being offline: when the
//!   peer's manifest still lists the file with an older mtime, we
//!   send it a FileDelete; when the peer's copy is newer than our
//!   tombstone, the file was recreated and we download it.
//! - Incoming files land in `.macwinsync-tmp/` and are only renamed
//!   into place after the full hash verifies (FileDone).
//! - Paths are validated on receipt: no `..`, no absolute paths, no
//!   backslashes — a malicious or buggy peer cannot write outside
//!   the sync folder.

use crate::protocol::{FileEntry, FILE_CHUNK_BYTES, FILE_TMP_DIR, MAX_FILE_BYTES};
use crate::{err, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A local change the scanner found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalChange {
    /// New or modified file; send FileMeta + chunks to every peer.
    Upsert(FileEntry),
    /// File vanished locally; record the tombstone, send FileDelete.
    Delete { path: String, deleted_ms: u64 },
}

/// What to do about one entry in a peer's manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAction {
    /// Our copy is missing or older: ask the peer for the file.
    Download(String),
    /// Our tombstone says we deleted this file after the peer's copy
    /// was written: tell the peer to delete its stale copy.
    DeleteRemote { path: String, deleted_ms: u64 },
}

/// Outcome of a FileMeta arriving from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaDecision {
    /// Start (or restart) receiving this file.
    Start,
    /// Our copy is newer or identical: ignore the transfer.
    Ignore,
}

/// Outcome of a FileChunk arriving from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkDecision {
    /// Appended; more chunks expected.
    Appended,
    /// Offset did not match the bytes received so far, or the transfer
    /// is unknown: discard the temp file; the sender re-sends on the
    /// next manifest exchange.
    Aborted,
}

/// Outcome of a FileDone arriving from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoneDecision {
    /// Hash verified; file committed into place.
    Committed,
    /// Hash or size mismatch; temp file discarded.
    Mismatch,
    /// No transfer in progress for this file.
    Unknown,
}

/// Outcome of applying a remote FileDelete locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// File deleted locally.
    Deleted,
    /// Our copy is newer than the delete: kept; the peer will be
    /// sent our version on the next manifest exchange.
    KeptNewer,
    /// No such local file.
    NotFound,
}

/// Files the scanner refuses to sync, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
}

/// A file being received from one peer.
struct IncomingFile {
    entry: FileEntry,
    received: u64,
    tmp_path: PathBuf,
}

/// True when a relative path is safe to join under the sync folder:
/// forward slashes only, no absolute path, no `..`, no empty segments,
/// no NUL. Anything else is rejected on receipt.
pub fn validate_rel_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains('\0') {
        return false;
    }
    if path.starts_with('/') {
        return false;
    }
    // Reject Windows drive letters ("C:/...") and UNC paths.
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        return false;
    }
    let mut saw_name = false;
    for part in path.split('/') {
        match part {
            "" | "." => return false,
            ".." => return false,
            _ => saw_name = true,
        }
    }
    saw_name
}

/// True when the scanner should skip this relative path entirely.
pub fn is_ignored(rel_path: &str) -> bool {
    // Our own temp directory, never synced.
    if rel_path == FILE_TMP_DIR || rel_path.starts_with(&format!("{FILE_TMP_DIR}/")) {
        return true;
    }
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
        || name.starts_with("~$")
        || name.ends_with(".tmp")
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// SHA-256 hex of a file, streamed (no whole-file buffering).
pub fn hash_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(crate::device::hex_encode(&h.finalize()))
}

/// Scan the sync folder into a manifest. Hashes are reused from
/// `prev` when (size, mtime) are unchanged, so a rescan of a big
/// settled folder is cheap. Returns the manifest plus skipped files
/// (oversize, unreadable, symlinks).
pub fn scan_dir(
    root: &Path,
    prev: Option<&BTreeMap<String, FileEntry>>,
) -> Result<(BTreeMap<String, FileEntry>, Vec<SkippedFile>)> {
    let mut out = BTreeMap::new();
    let mut skipped = Vec::new();
    scan_rec(root, Path::new(""), prev, &mut out, &mut skipped)?;
    Ok((out, skipped))
}

fn scan_rec(
    root: &Path,
    rel: &Path,
    prev: Option<&BTreeMap<String, FileEntry>>,
    out: &mut BTreeMap<String, FileEntry>,
    skipped: &mut Vec<SkippedFile>,
) -> Result<()> {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for item in entries {
        let item = item?;
        let ft = item.file_type()?;
        if ft.is_symlink() {
            skipped.push(SkippedFile {
                path: rel_path_of(root, &item.path()),
                reason: "symlink".to_string(),
            });
            continue;
        }
        let child_rel = rel.join(item.file_name());
        let rel_str = child_rel.to_string_lossy().replace('\\', "/");
        if ft.is_dir() {
            if is_ignored(&rel_str) {
                continue;
            }
            scan_rec(root, &child_rel, prev, out, skipped)?;
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        if is_ignored(&rel_str) {
            continue;
        }
        let meta = match item.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size = meta.len();
        if size > MAX_FILE_BYTES {
            skipped.push(SkippedFile {
                path: rel_str.clone(),
                reason: format!("larger than {} MiB", MAX_FILE_BYTES / (1024 * 1024)),
            });
            continue;
        }
        let mtime = mtime_ms(&meta);
        let hash = match prev.and_then(|p| p.get(&rel_str)) {
            Some(old) if old.size == size && old.mtime_ms == mtime => old.hash.clone(),
            _ => match hash_file(&item.path()) {
                Ok(h) => h,
                Err(_) => continue,
            },
        };
        out.insert(
            rel_str.clone(),
            FileEntry {
                path: rel_str,
                size,
                hash,
                mtime_ms: mtime,
            },
        );
    }
    Ok(())
}

fn rel_path_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

/// Read one chunk of a local file for sending.
pub fn read_chunk(root: &Path, rel_path: &str, offset: u64) -> Result<Vec<u8>> {
    if !validate_rel_path(rel_path) {
        return Err(err(format!("unsafe file path: {rel_path}")));
    }
    let full = join_under(root, rel_path)?;
    let mut f = std::fs::File::open(&full)?;
    use std::io::Seek;
    f.seek(std::io::SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Join a validated relative path under the root, verifying the result
/// stays inside the root (defence in depth against `..`).
pub fn join_under(root: &Path, rel_path: &str) -> Result<PathBuf> {
    if !validate_rel_path(rel_path) {
        return Err(err(format!("unsafe file path: {rel_path}")));
    }
    let joined = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    // The joined path must stay under root even after normalisation.
    let mut normal = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => return Err(err(format!("unsafe file path: {rel_path}"))),
            Component::CurDir => {}
            other => normal.push(other.as_os_str()),
        }
    }
    Ok(normal)
}

fn set_mtime(path: &Path, mtime_ms: u64) {
    let t = UNIX_EPOCH + Duration::from_millis(mtime_ms);
    let _ = filetime_set(path, t);
}

/// Best-effort mtime set (uses std only: File::set_times is stable
/// since Rust 1.75 via `std::fs::File::set_times`).
fn filetime_set(path: &Path, t: SystemTime) -> std::io::Result<()> {
    let f = std::fs::File::open(path)?;
    f.set_times(std::fs::FileTimes::new().set_modified(t))
}

pub struct FileEngine {
    root: PathBuf,
    /// Last scanned local manifest.
    local: BTreeMap<String, FileEntry>,
    /// Remote manifests per peer id.
    remote: HashMap<String, BTreeMap<String, FileEntry>>,
    /// Deleted locally, awaiting the peer's acknowledgement:
    /// path -> deletion ms. Persisted by the app.
    tombstones: HashMap<String, u64>,
    /// In-progress incoming transfers, keyed by (peer id, path).
    incoming: HashMap<(String, String), IncomingFile>,
    /// Files fully synced (either direction) since start.
    pub files_synced: u64,
}

impl FileEngine {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            local: BTreeMap::new(),
            remote: HashMap::new(),
            tombstones: HashMap::new(),
            incoming: HashMap::new(),
            files_synced: 0,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Point the engine at a new sync folder (the user changed the
    /// setting). Local/remote manifests and in-progress transfers are
    /// dropped — the next scan rebuilds the manifest from scratch and
    /// the next manifest exchange re-syncs. Tombstones survive: a file
    /// deleted in the old folder stays deleted.
    pub fn set_root(&mut self, root: PathBuf) {
        self.root = root;
        self.local.clear();
        self.remote.clear();
        self.incoming.clear();
    }

    pub fn local_manifest(&self) -> Vec<FileEntry> {
        self.local.values().cloned().collect()
    }

    pub fn local_entry(&self, path: &str) -> Option<&FileEntry> {
        self.local.get(path)
    }

    pub fn tombstones(&self) -> &HashMap<String, u64> {
        &self.tombstones
    }

    pub fn set_tombstones(&mut self, tombstones: HashMap<String, u64>) {
        self.tombstones = tombstones;
    }

    /// Drop tombstones for files that exist again under the sync
    /// root (Phase 0, Issue #3). Returns how many were pruned.
    ///
    /// This is the same rule the scanner already applies in
    /// `on_local_scan` (a reappearing file clears its tombstone) —
    /// the startup pass just applies it before the first scan, so a
    /// file recreated between the last scan and a crash does not
    /// stay tombstoned. Only the safe case is pruned: a tombstone
    /// whose path is not a valid rel path, or whose file is still
    /// absent, is kept.
    pub fn prune_stale_tombstones(&mut self) -> usize {
        let before = self.tombstones.len();
        self.tombstones
            .retain(|path, _| !validate_rel_path(path) || !self.root.join(path).is_file());
        before - self.tombstones.len()
    }

    /// Feed a fresh scan. Returns local changes: new/modified files
    /// to push, and vanished files to tombstone + delete remotely.
    /// A vanished file that reappears clears its tombstone.
    pub fn on_local_scan(
        &mut self,
        manifest: BTreeMap<String, FileEntry>,
        now_ms: u64,
    ) -> Vec<LocalChange> {
        let mut changes = Vec::new();
        for (path, entry) in &manifest {
            if self.local.get(path) != Some(entry) {
                self.tombstones.remove(path);
                changes.push(LocalChange::Upsert(entry.clone()));
            }
        }
        for path in self.local.keys() {
            if !manifest.contains_key(path) {
                self.tombstones.insert(path.clone(), now_ms);
                changes.push(LocalChange::Delete {
                    path: path.clone(),
                    deleted_ms: now_ms,
                });
            }
        }
        self.local = manifest;
        changes
    }

    /// A peer's manifest arrived. Returns what to do: download files
    /// we lack or hold older, and tell the peer to delete files we
    /// tombstoned after its copy was written.
    pub fn on_remote_manifest(
        &mut self,
        peer_id: &str,
        files: Vec<FileEntry>,
    ) -> Vec<RemoteAction> {
        let mut actions = Vec::new();
        let remote: BTreeMap<String, FileEntry> =
            files.into_iter().map(|e| (e.path.clone(), e)).collect();
        for (path, entry) in &remote {
            if !validate_rel_path(path) {
                continue;
            }
            match self.local.get(path) {
                None => {
                    // No local copy — but if we tombstoned it after
                    // the peer's copy was written, the peer is stale.
                    match self.tombstones.get(path) {
                        Some(&deleted_ms) if deleted_ms > entry.mtime_ms => {
                            actions.push(RemoteAction::DeleteRemote {
                                path: path.clone(),
                                deleted_ms,
                            });
                        }
                        _ => actions.push(RemoteAction::Download(path.clone())),
                    }
                }
                Some(local) => {
                    if entry.mtime_ms > local.mtime_ms && entry.hash != local.hash {
                        actions.push(RemoteAction::Download(path.clone()));
                    }
                }
            }
        }
        // A path in our tombstones that the peer still lists with an
        // older mtime is already handled above (local missing +
        // tombstone newer -> DeleteRemote); nothing more to do here.
        self.remote.insert(peer_id.to_string(), remote);
        actions
    }

    /// A FileMeta arrived: decide whether to receive this file.
    /// Our copy wins when it is newer or identical.
    pub fn on_remote_meta(&mut self, peer_id: &str, entry: &FileEntry) -> MetaDecision {
        if !validate_rel_path(&entry.path) {
            return MetaDecision::Ignore;
        }
        if entry.size > MAX_FILE_BYTES {
            return MetaDecision::Ignore;
        }
        if let Some(local) = self.local.get(&entry.path) {
            if local.mtime_ms >= entry.mtime_ms && local.hash != entry.hash {
                return MetaDecision::Ignore; // we are newer
            }
            if local.hash == entry.hash {
                return MetaDecision::Ignore; // identical already
            }
        }
        // (Re)start the transfer: fresh temp file, offset 0.
        let tmp_path = self.tmp_path(peer_id, &entry.path);
        let _ = std::fs::create_dir_all(self.root.join(FILE_TMP_DIR));
        if std::fs::File::create(&tmp_path).is_err() {
            return MetaDecision::Ignore;
        }
        self.incoming.insert(
            (peer_id.to_string(), entry.path.clone()),
            IncomingFile {
                entry: entry.clone(),
                received: 0,
                tmp_path,
            },
        );
        MetaDecision::Start
    }

    /// A FileChunk arrived: append it when the offset matches, else
    /// abort the transfer (the sender re-sends on the next manifest
    /// exchange).
    pub fn on_remote_chunk(
        &mut self,
        peer_id: &str,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> ChunkDecision {
        let key = (peer_id.to_string(), path.to_string());
        let (tmp_path, received, size) = {
            let Some(inc) = self.incoming.get(&key) else {
                return ChunkDecision::Aborted;
            };
            (inc.tmp_path.clone(), inc.received, inc.entry.size)
        };
        if offset != received || offset + data.len() as u64 > size {
            self.abort_incoming(&key);
            return ChunkDecision::Aborted;
        }
        let ok = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp_path)?;
            f.write_all(data)?;
            Ok(())
        })();
        if ok.is_err() {
            self.abort_incoming(&key);
            return ChunkDecision::Aborted;
        }
        if let Some(inc) = self.incoming.get_mut(&key) {
            inc.received += data.len() as u64;
        }
        ChunkDecision::Appended
    }

    /// Drop an in-progress transfer and its temp file.
    fn abort_incoming(&mut self, key: &(String, String)) {
        if let Some(inc) = self.incoming.remove(key) {
            let _ = std::fs::remove_file(&inc.tmp_path);
        }
    }

    /// A FileDone arrived: verify size + hash, then atomically rename
    /// the temp file into place and stamp the sender's mtime.
    pub fn on_remote_done(&mut self, peer_id: &str, entry: &FileEntry) -> DoneDecision {
        let key = (peer_id.to_string(), entry.path.clone());
        let Some(inc) = self.incoming.remove(&key) else {
            return DoneDecision::Unknown;
        };
        if inc.received != entry.size || inc.entry.hash != entry.hash {
            let _ = std::fs::remove_file(&inc.tmp_path);
            return DoneDecision::Mismatch;
        }
        let actual = match hash_file(&inc.tmp_path) {
            Ok(h) => h,
            Err(_) => {
                let _ = std::fs::remove_file(&inc.tmp_path);
                return DoneDecision::Mismatch;
            }
        };
        if actual != entry.hash {
            let _ = std::fs::remove_file(&inc.tmp_path);
            return DoneDecision::Mismatch;
        }
        let dest = match join_under(&self.root, &entry.path) {
            Ok(p) => p,
            Err(_) => {
                let _ = std::fs::remove_file(&inc.tmp_path);
                return DoneDecision::Mismatch;
            }
        };
        if let Some(parent) = dest.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                let _ = std::fs::remove_file(&inc.tmp_path);
                return DoneDecision::Mismatch;
            }
        }
        if std::fs::rename(&inc.tmp_path, &dest).is_err() {
            let _ = std::fs::remove_file(&inc.tmp_path);
            return DoneDecision::Mismatch;
        }
        set_mtime(&dest, entry.mtime_ms);
        self.local.insert(entry.path.clone(), entry.clone());
        self.tombstones.remove(&entry.path);
        self.files_synced += 1;
        DoneDecision::Committed
    }

    /// A FileDelete arrived: delete our copy when it is not newer
    /// than the delete.
    pub fn on_remote_delete(&mut self, path: &str, deleted_ms: u64) -> DeleteOutcome {
        if !validate_rel_path(path) {
            return DeleteOutcome::NotFound;
        }
        match self.local.get(path) {
            None => DeleteOutcome::NotFound,
            Some(local) if local.mtime_ms > deleted_ms => DeleteOutcome::KeptNewer,
            Some(_) => {
                let full = match join_under(&self.root, path) {
                    Ok(p) => p,
                    Err(_) => return DeleteOutcome::NotFound,
                };
                let _ = std::fs::remove_file(&full);
                self.local.remove(path);
                DeleteOutcome::Deleted
            }
        }
    }

    /// A FileRequest arrived: return our entry when we have the file.
    pub fn on_file_request(&self, path: &str) -> Option<FileEntry> {
        if !validate_rel_path(path) {
            return None;
        }
        self.local.get(path).cloned()
    }

    /// Temp path for an incoming transfer: hex of the rel path, so no
    /// directory traversal is possible through the file name.
    fn tmp_path(&self, peer_id: &str, rel_path: &str) -> PathBuf {
        let mut h = Sha256::new();
        h.update(rel_path.as_bytes());
        let digest = crate::device::hex_encode(&h.finalize());
        self.root
            .join(FILE_TMP_DIR)
            .join(format!("{peer_id}-{}.part", &digest[..16]))
    }
}

/// Delete orphaned incoming-transfer temp files (`.part`) left by a
/// crashed or interrupted run (Phase 0, Issue #3). Returns how many
/// files were removed.
///
/// Safe to delete: a `.part` file is an unrenamed incoming transfer
/// with no persistent index — the next manifest exchange
/// re-downloads the file from scratch. Call only at startup, before
/// any transfer thread runs: a live transfer's `.part` is
/// indistinguishable from an orphaned one. Files that are not
/// `*.part`, and a missing tmp dir, are left alone; errors are
/// swallowed per file.
pub fn cleanup_stale_parts(root: &Path) -> usize {
    let dir = root.join(FILE_TMP_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "part") && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root() -> PathBuf {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().to_path_buf();
        // Leak the tempdir so the path stays alive for the test.
        std::mem::forget(d);
        p
    }

    fn write_file(root: &Path, rel: &str, content: &str) -> FileEntry {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::File::create(&full).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        drop(f);
        let meta = std::fs::metadata(&full).unwrap();
        FileEntry {
            path: rel.to_string(),
            size: meta.len(),
            hash: hash_file(&full).unwrap(),
            mtime_ms: mtime_ms(&meta),
        }
    }

    #[test]
    fn validate_rel_path_rejects_escapes() {
        assert!(validate_rel_path("a/b.txt"));
        assert!(validate_rel_path("notes/2026-12-03.md"));
        assert!(!validate_rel_path(""));
        assert!(!validate_rel_path("/etc/passwd"));
        assert!(!validate_rel_path("../secret"));
        assert!(!validate_rel_path("a/../../b"));
        assert!(!validate_rel_path("a/../b"));
        assert!(!validate_rel_path("C:/Windows/x"));
        assert!(!validate_rel_path("a\\b.txt"));
        assert!(!validate_rel_path("a//b"));
        assert!(!validate_rel_path("a/./b"));
    }

    #[test]
    fn ignored_names_are_skipped() {
        assert!(is_ignored(".DS_Store"));
        assert!(is_ignored("sub/.DS_Store"));
        assert!(is_ignored("Thumbs.db"));
        assert!(is_ignored("~$doc.docx"));
        assert!(is_ignored("x.tmp"));
        assert!(is_ignored(".macwinsync-tmp/abc.part"));
        assert!(!is_ignored("notes.txt"));
        assert!(!is_ignored("tmp.txt"));
    }

    #[test]
    fn scan_diff_detects_upsert_and_delete() {
        let root = tmp_root();
        write_file(&root, "a.txt", "hello");
        let (m1, skipped) = scan_dir(&root, None).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(m1.len(), 1);
        let mut eng = FileEngine::new(root.clone());
        let changes = eng.on_local_scan(m1.clone(), 1000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Upsert(e) if e.path == "a.txt"));

        // No change on a rescan.
        let (m2, _) = scan_dir(&root, Some(&m1)).unwrap();
        assert!(eng.on_local_scan(m2, 2000).is_empty());

        // Modify, then delete.
        write_file(&root, "a.txt", "hello world, longer");
        let (m3, _) = scan_dir(&root, Some(&m1)).unwrap();
        let changes = eng.on_local_scan(m3.clone(), 3000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Upsert(e) if e.path == "a.txt"));
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let (m4, _) = scan_dir(&root, Some(&m3)).unwrap();
        let changes = eng.on_local_scan(m4, 4000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Delete { path, .. } if path == "a.txt"));
        assert_eq!(eng.tombstones().get("a.txt"), Some(&4000));
    }

    #[test]
    fn remote_manifest_drives_download_and_tombstone_delete() {
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        // Peer has a file we lack -> download.
        let remote = FileEntry {
            path: "b.txt".to_string(),
            size: 3,
            hash: "abc".to_string(),
            mtime_ms: 1000,
        };
        let actions = eng.on_remote_manifest("peer", vec![remote.clone()]);
        assert_eq!(actions, vec![RemoteAction::Download("b.txt".to_string())]);
        // We deleted b.txt locally after the peer's copy was written:
        // the peer's stale copy must go.
        eng.tombstones.insert("b.txt".to_string(), 1500);
        let actions = eng.on_remote_manifest("peer", vec![remote]);
        assert_eq!(
            actions,
            vec![RemoteAction::DeleteRemote {
                path: "b.txt".to_string(),
                deleted_ms: 1500
            }]
        );
    }

    #[test]
    fn incoming_transfer_commits_only_after_hash_match() {
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        let content = b"file contents here";
        let mut h = Sha256::new();
        h.update(content);
        let entry = FileEntry {
            path: "sub/f.txt".to_string(),
            size: content.len() as u64,
            hash: crate::device::hex_encode(&h.finalize()),
            mtime_ms: 5000,
        };
        assert_eq!(eng.on_remote_meta("peer", &entry), MetaDecision::Start);
        // Wrong offset aborts.
        assert_eq!(
            eng.on_remote_chunk("peer", "sub/f.txt", 5, b"xxxxx"),
            ChunkDecision::Aborted
        );
        // Restart and deliver correctly, in two chunks.
        assert_eq!(eng.on_remote_meta("peer", &entry), MetaDecision::Start);
        assert_eq!(
            eng.on_remote_chunk("peer", "sub/f.txt", 0, &content[..10]),
            ChunkDecision::Appended
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "sub/f.txt", 10, &content[10..]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(
            std::fs::read(root.join("sub/f.txt")).unwrap(),
            content.to_vec()
        );
        assert_eq!(eng.local_entry("sub/f.txt").unwrap().hash, entry.hash);
        assert_eq!(eng.files_synced, 1);
    }

    #[test]
    fn remote_delete_keeps_newer_local_copy() {
        let root = tmp_root();
        let entry = write_file(&root, "k.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan([(entry.path.clone(), entry.clone())].into(), 1000);
        // Delete stamped older than our copy's real mtime: kept.
        assert_eq!(
            eng.on_remote_delete("k.txt", entry.mtime_ms - 1000),
            DeleteOutcome::KeptNewer
        );
        assert!(root.join("k.txt").exists());
        // Delete stamped newer than our copy: deleted.
        assert_eq!(
            eng.on_remote_delete("k.txt", entry.mtime_ms + 1000),
            DeleteOutcome::Deleted
        );
        assert!(!root.join("k.txt").exists());
    }

    #[test]
    fn cleanup_stale_parts_removes_only_part_files() {
        let root = tmp_root();
        let tmp = root.join(FILE_TMP_DIR);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("peer-0123456789abcdef.part"), b"partial").unwrap();
        std::fs::write(tmp.join("peer-fedcba9876543210.part"), b"partial").unwrap();
        std::fs::write(tmp.join("keep.txt"), b"not a transfer").unwrap();
        assert_eq!(cleanup_stale_parts(&root), 2);
        assert!(!tmp.join("peer-0123456789abcdef.part").exists());
        assert!(!tmp.join("peer-fedcba9876543210.part").exists());
        assert!(tmp.join("keep.txt").exists());
        // Second run: nothing left to remove.
        assert_eq!(cleanup_stale_parts(&root), 0);
    }

    #[test]
    fn cleanup_stale_parts_missing_tmp_dir_is_zero() {
        let root = tmp_root();
        assert_eq!(cleanup_stale_parts(&root), 0);
    }

    #[test]
    fn prune_stale_tombstones_drops_recreated_files_only() {
        let root = tmp_root();
        write_file(&root, "back.txt", "recreated after a crash");
        let mut eng = FileEngine::new(root);
        eng.tombstones.insert("back.txt".to_string(), 1000);
        eng.tombstones.insert("gone.txt".to_string(), 1000);
        assert_eq!(eng.prune_stale_tombstones(), 1);
        assert!(!eng.tombstones().contains_key("back.txt"));
        assert!(eng.tombstones().contains_key("gone.txt"));
    }
}
