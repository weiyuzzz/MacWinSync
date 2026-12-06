//! File sync engine (v0.2): manifest scan/diff, tombstones, incoming
//! transfers. Pure logic plus the small filesystem operations it owns
//! (scan, hash, atomic commit, delete) — no sockets, no clipboard.
//! The desktop app drives it from a scanner thread (local changes),
//! the per-connection readers (remote envelopes), and the sender
//! worker (outgoing envelopes).
//!
//! Rules, in short:
//! - A file is identified by its path relative to the sync folder.
//! - A remote version is taken when only the remote side changed
//!   since both sides last agreed on the file's content; mtime no
//!   longer decides on its own, so a skewed clock cannot silently
//!   lose an edit (Phase 2, Issue #4).
//! - When both sides changed the same file since agreement (or both
//!   created it independently), the remote version is applied but
//!   the local version is first preserved as a conflict file
//!   `name (conflict, <device>, <time>).ext` next to the original —
//!   never silently overwritten, never silently deleted. The same
//!   applies when the remote side deleted a file we edited: the
//!   local version is preserved as a conflict file and the delete
//!   is then applied. Each conflict is counted and recorded for
//!   the status window (`conflicts`, `latest_conflict`).
//! - A delayed manifest listing content both sides already agreed
//!   on is ignored, never resurrected over newer content. A peer
//!   deliberately reverting to an older version rewrites the file
//!   (new mtime), so the revert still propagates.
//! - Conflict files are ordinary synced files: that is how the
//!   loser's version reaches the other end. They converge like any
//!   file (same hash on both sides stops the exchange), so they do
//!   not loop; repeated conflicts on one file get distinct names.
//! - Deletes are tombstones (path -> deletion ms), persisted in the
//!   store, so a delete survives the peer being offline: when the
//!   peer's manifest still lists the file with an older mtime, we
//!   send it a FileDelete; when the peer's copy is newer than our
//!   tombstone, the file was recreated and we download it.
//! - Incoming files land in `.macwinsync-tmp/` and are only renamed
//!   into place after the full hash verifies (FileDone).
//! - Transfers resume (Phase 2, #10): an interrupted transfer keeps
//!   its temp file and its received offset, and the next FileMeta for
//!   the same content (same hash + size) picks up where it stopped —
//!   the receiver reports the offset in FileRequest and the sender
//!   resumes from it. A sender that restarts from 0 anyway (an old
//!   peer ignoring the offset) is handled by truncating the temp
//!   file and taking the new stream from the start. Completion still
//!   requires the full hash check: a corrupt or partial temp file is
//!   never renamed into place.
//! - Paths are validated on receipt: no `..`, no absolute paths, no
//!   backslashes — a malicious or buggy peer cannot write outside
//!   the sync folder.

use crate::protocol::{FileEntry, FILE_CHUNK_BYTES, FILE_TMP_DIR, MAX_FILE_BYTES};
use crate::{err, Result};
use chrono::{Local, TimeZone};
use serde::Serialize;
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
    /// Start receiving this file. `resume_from` is the byte offset
    /// the transfer continues at (Phase 2, #10): 0 for a fresh
    /// transfer, or the retained received count when the same
    /// content (same hash + size) was already partly received and
    /// its temp file is still intact.
    Start { resume_from: u64 },
    /// Our copy is newer or identical: ignore the transfer.
    Ignore,
}

/// Outcome of a FileChunk arriving from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkDecision {
    /// Appended; more chunks expected.
    Appended,
    /// Offset did not match the bytes received so far, or the transfer
    /// is unknown: the chunk is dropped, but the temp file and the
    /// transfer state are RETAINED (Phase 2, #10) — the sender
    /// re-sends on the next manifest exchange and resumes from the
    /// retained offset instead of restarting from 0. Only a
    /// FileDone hash/size mismatch discards the temp file, because
    /// then the received bytes are proven wrong.
    Aborted,
}

/// Outcome of a FileDone arriving from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoneDecision {
    /// Hash verified; file committed into place.
    Committed,
    /// Hash verified; file committed, but our locally-modified
    /// version diverged from the remote one, so it was first
    /// preserved as the conflict file named here (Phase 2, #4).
    CommittedWithConflict { conflict_path: String },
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
    /// Our copy had been modified since both sides agreed on it:
    /// it was preserved as the conflict file named here, then the
    /// remote delete was applied (Phase 2, #4).
    ConflictDeleted { conflict_path: String },
    /// Our copy was preserved as a conflict file but the copy
    /// failed (disk full, permissions): the file was kept, not
    /// deleted — the next manifest exchange re-drives the delete
    /// once the disk problem is fixed. Never silently deletes a
    /// local edit we could not preserve.
    PreserveFailed,
    /// No such local file.
    NotFound,
}

/// How a file conflict arose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Both sides edited the same file since agreement.
    Edit,
    /// The remote side deleted a file we had edited.
    Delete,
}

/// One recorded file conflict: the local version was preserved as a
/// conflict file instead of being silently overwritten or deleted.
/// The desktop app surfaces the count + latest record in the status
/// window; the in-app log carries one line per conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictRecord {
    /// The synced path whose versions diverged.
    pub path: String,
    /// The conflict file holding the preserved local version.
    pub conflict_path: String,
    pub kind: ConflictKind,
    /// Local wall-clock ms when the conflict was recorded.
    pub at_ms: u64,
}

/// How a remote version relates to our local copy and the last
/// content both sides agreed on. mtime is deliberately not a
/// deciding factor here: with skewed clocks the "later" write can
/// be the older edit, so content-vs-agreement decides instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionRelation {
    /// Both sides hold the same content.
    Same,
    /// The remote side still holds the last agreed content (it has
    /// not changed the file since agreement, whatever its mtime
    /// says): our local version, if any, stands.
    RemoteUnchanged,
    /// The remote content is an ancestor both sides already agreed
    /// on (a delayed manifest): ignore it, never resurrect old
    /// content over newer content.
    StaleAncestor,
    /// Only the remote side changed since agreement: take it.
    RemoteChanged,
    /// Both sides changed since agreement (or both created the file
    /// independently): take the remote copy, but first preserve
    /// ours as a conflict file.
    Diverged,
}

/// Recent contents both sides agreed on, kept per path, newest
/// last. Bounded: only the last few agreements are needed to
/// recognise a delayed manifest.
const AGREED_HISTORY: usize = 8;

/// Marker that identifies a conflict file by name.
const CONFLICT_MARKER: &str = " (conflict, ";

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
    read_chunk_sized(root, rel_path, offset, FILE_CHUNK_BYTES)
}

/// Read at most `max_bytes` of a local file for sending, starting at
/// `offset`. The size is clamped to `[1, FILE_CHUNK_BYTES]`: the
/// sender uses a smaller chunk on a slow link (Phase 2, #9 — see
/// `protocol::chunk_bytes_for`), but never more than one protocol
/// chunk. The receiver accepts any chunk length, so a smaller chunk
/// needs no negotiation.
pub fn read_chunk_sized(
    root: &Path,
    rel_path: &str,
    offset: u64,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if !validate_rel_path(rel_path) {
        return Err(err(format!("unsafe file path: {rel_path}")));
    }
    let full = join_under(root, rel_path)?;
    let mut f = std::fs::File::open(&full)?;
    use std::io::Seek;
    f.seek(std::io::SeekFrom::Start(offset))?;
    let n = max_bytes.clamp(1, FILE_CHUNK_BYTES);
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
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

/// Local wall-clock time as `YYYY-MM-DD HH-MM-SS`. Colons are illegal
/// in Windows file names, so `-` separates the time fields. Local
/// time, not UTC: the name is for a human reading the folder, and
/// the device name next to it says whose clock it was.
fn local_time_stamp(now_ms: u64) -> String {
    match Local.timestamp_millis_opt(now_ms as i64).single() {
        Some(dt) => dt.format("%Y-%m-%d %H-%M-%S").to_string(),
        None => format!("{now_ms}"),
    }
}

/// Sanitize a device name for use in a file name: path separators,
/// Windows-illegal characters and control characters become `-`.
/// A name that sanitizes to nothing falls back to "device".
fn sanitize_device_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "device".to_string();
    }
    // Cap the length so the file name stays usable (char-boundary
    // safe: truncate on a char boundary, not a byte index).
    let mut end = trimmed.len().min(32);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}

/// Build the conflict-file name for `rel_path`: the preserved local
/// version sits next to the original as
/// `name (conflict, <device>, <time>).ext` (no extension when the
/// original has none; a multi-dot stem keeps everything but the
/// last extension, e.g. `archive.tar (conflict, ...).gz`). Pure
/// (no I/O) so tests can pin the naming. `counter` inserts
/// ` (2)`, ` (3)`, … after the closing paren when a conflict file
/// from the same second already exists.
fn conflict_file_name(
    rel_path: &str,
    device_name: &str,
    now_ms: u64,
    counter: Option<u32>,
) -> String {
    let (dir, file) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel_path),
    };
    let (stem, ext) = match file.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (file, None),
    };
    let device = sanitize_device_name(device_name);
    let stamp = local_time_stamp(now_ms);
    let suffix = counter.map(|n| format!(" ({n})")).unwrap_or_default();
    let name = match ext {
        Some(e) => format!("{stem} (conflict, {device}, {stamp}){suffix}.{e}"),
        None => format!("{stem} (conflict, {device}, {stamp}){suffix}"),
    };
    match dir {
        Some(d) => format!("{d}/{name}"),
        None => name,
    }
}

/// True when the file name carries the conflict marker. A conflict
/// file is an ordinary synced file (that is how the loser's version
/// reaches the other end); this only identifies it for tests and
/// diagnostics, it is not an exclusion from sync.
pub fn is_conflict_file(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    name.contains(CONFLICT_MARKER)
}

/// Classify a remote version against our local copy and the recent
/// agreements for the path. `agreed` is newest-last; an empty or
/// missing history means the two sides never agreed on this path,
/// so any content difference is a divergence (both created the
/// file independently, or the peer's copy predates any exchange).
fn classify(
    agreed: &HashMap<String, Vec<FileEntry>>,
    local: &FileEntry,
    remote: &FileEntry,
) -> VersionRelation {
    if local.hash == remote.hash {
        return VersionRelation::Same;
    }
    let Some(history) = agreed.get(&local.path) else {
        return VersionRelation::Diverged;
    };
    let Some(latest) = history.last() else {
        return VersionRelation::Diverged;
    };
    if remote.hash == latest.hash {
        // The peer holds the agreed content (possibly re-stamped):
        // no content change on its side — our local version stands.
        return VersionRelation::RemoteUnchanged;
    }
    // A remote copy we already agreed on, with an mtime no newer
    // than the agreement's, is a delayed manifest, not a new
    // version. A peer deliberately reverting to an ancestor
    // rewrites the file (new mtime), so the revert still
    // propagates instead of being mistaken for stale.
    if history
        .iter()
        .any(|a| a.hash == remote.hash && remote.mtime_ms <= a.mtime_ms)
    {
        return VersionRelation::StaleAncestor;
    }
    if local.hash == latest.hash {
        return VersionRelation::RemoteChanged;
    }
    VersionRelation::Diverged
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
    /// Device name used in conflict file names
    /// (`name (conflict, <device>, <time>).ext`). Set by the
    /// desktop app from the device identity; "device" when unset.
    device_name: String,
    /// Recent contents both sides agreed on, per path, newest last
    /// (capped at AGREED_HISTORY). The newest entry is the baseline
    /// for conflict detection; older entries recognise a delayed
    /// manifest listing an ancestor, so a stale copy is never
    /// resurrected over newer content.
    agreed: HashMap<String, Vec<FileEntry>>,
    /// File conflicts recorded since start (both directions).
    pub conflicts: u64,
    /// The most recent conflict, for the status window.
    pub latest_conflict: Option<ConflictRecord>,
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
            device_name: String::new(),
            agreed: HashMap::new(),
            conflicts: 0,
            latest_conflict: None,
        }
    }

    /// Name used in conflict file names. The desktop app calls this
    /// once at startup from the device identity; until then conflict
    /// files fall back to "device".
    pub fn set_device_name(&mut self, name: String) {
        self.device_name = name;
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Point the engine at a new sync folder (the user changed the
    /// setting). Local/remote manifests and in-progress transfers are
    /// dropped — the next scan rebuilds the manifest from scratch and
    /// the next manifest exchange re-syncs. Tombstones survive: a file
    /// deleted in the old folder stays deleted. Agreement history is
    /// dropped with the manifests: it describes the old folder's
    /// contents, and the next exchange re-establishes it (a path
    /// both sides created independently in the new folder is then
    /// correctly treated as a divergence).
    pub fn set_root(&mut self, root: PathBuf) {
        self.root = root;
        self.local.clear();
        self.remote.clear();
        self.incoming.clear();
        self.agreed.clear();
    }

    /// Record that both sides now hold `entry` for its path (same
    /// hash seen in a peer manifest, or a remote version just
    /// committed). Keeps the last AGREED_HISTORY entries, newest
    /// last. Re-agreeing the newest content is a no-op.
    fn record_agreed(&mut self, entry: &FileEntry) {
        let history = self.agreed.entry(entry.path.clone()).or_default();
        if history.last().is_some_and(|e| e.hash == entry.hash) {
            return;
        }
        history.push(entry.clone());
        if history.len() > AGREED_HISTORY {
            history.remove(0);
        }
    }

    /// The local file's current state: the scanned entry when the
    /// disk file still matches it, else a fresh hash when (size,
    /// mtime) moved (edited mid-transfer), else None when the file
    /// is gone from disk or unreadable. The (size, mtime) fast path
    /// keeps the common case free; only a file that actually moved
    /// during a transfer pays for a re-hash.
    fn current_local(&self, path: &str) -> Option<FileEntry> {
        let scanned = self.local.get(path)?;
        let full = join_under(&self.root, path).ok()?;
        let meta = std::fs::metadata(&full).ok()?;
        if meta.len() == scanned.size && mtime_ms(&meta) == scanned.mtime_ms {
            return Some(scanned.clone());
        }
        let hash = hash_file(&full).ok()?;
        Some(FileEntry {
            path: path.to_string(),
            size: meta.len(),
            hash,
            mtime_ms: mtime_ms(&meta),
        })
    }

    /// First free conflict path for `rel_path`: the base name, then
    /// ` (2)`, ` (3)`, … when a conflict file from the same second
    /// already exists, so a repeated conflict never overwrites an
    /// earlier one.
    fn unique_conflict_path(&self, rel_path: &str, now_ms: u64) -> Result<String> {
        let base = conflict_file_name(rel_path, &self.device_name, now_ms, None);
        if !self.root.join(&base).exists() {
            return Ok(base);
        }
        for n in 2..=1000u32 {
            let candidate = conflict_file_name(rel_path, &self.device_name, now_ms, Some(n));
            if !self.root.join(&candidate).exists() {
                return Ok(candidate);
            }
        }
        Err(err(format!(
            "too many conflict files for {rel_path} at the same second"
        )))
    }

    /// Preserve the current local file at `rel_path` as a conflict
    /// file (copy, never move: the original stays until the caller
    /// commits the remote version over it or deletes it). Returns
    /// the conflict rel path, or None when the source is already
    /// gone from disk — there is nothing to preserve. The copy is
    /// streamed, so it works for large files; the caller decides
    /// what to do when the copy fails (fail closed, never overwrite
    /// a local file that could not be preserved).
    fn preserve_conflict(&self, rel_path: &str, now_ms: u64) -> Result<Option<String>> {
        let full = join_under(&self.root, rel_path)?;
        if !full.is_file() {
            return Ok(None);
        }
        let conflict_rel = self.unique_conflict_path(rel_path, now_ms)?;
        let conflict_full = join_under(&self.root, &conflict_rel)?;
        if let Some(parent) = conflict_full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&full, &conflict_full)?;
        Ok(Some(conflict_rel))
    }

    /// Count a conflict and remember it for the status window.
    fn record_conflict(
        &mut self,
        path: &str,
        conflict_path: String,
        kind: ConflictKind,
        now_ms: u64,
    ) {
        self.conflicts += 1;
        self.latest_conflict = Some(ConflictRecord {
            path: path.to_string(),
            conflict_path,
            kind,
            at_ms: now_ms,
        });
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
    /// tombstoned after its copy was written. A remote version is
    /// downloaded when only the remote side changed since agreement
    /// or when both sides diverged (the conflict is preserved at
    /// commit time, in on_remote_done) — mtime no longer gates the
    /// download, so a skewed clock cannot silently drop the peer's
    /// edit. A delayed manifest listing an ancestor we already
    /// agreed on downloads nothing.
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
            match self.local.get(path).cloned() {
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
                Some(local) => match classify(&self.agreed, &local, entry) {
                    VersionRelation::Same => {
                        self.record_agreed(&local);
                    }
                    VersionRelation::RemoteUnchanged | VersionRelation::StaleAncestor => {}
                    VersionRelation::RemoteChanged | VersionRelation::Diverged => {
                        actions.push(RemoteAction::Download(path.clone()));
                    }
                },
            }
        }
        // A path in our tombstones that the peer still lists with an
        // older mtime is already handled above (local missing +
        // tombstone newer -> DeleteRemote); nothing more to do here.
        self.remote.insert(peer_id.to_string(), remote);
        actions
    }

    /// A FileMeta arrived: decide whether to receive this file.
    /// Started when only the remote side changed since agreement or
    /// when both sides diverged (the conflict is preserved at commit
    /// time, in on_remote_done). Ignored when the content already
    /// matches, when the peer still holds the agreed content, or
    /// when the transfer is a stale ancestor — mtime no longer
    /// decides, so a skewed clock cannot silently drop the peer's
    /// edit.
    ///
    /// Resume (Phase 2, #10): when a transfer for the same content
    /// (same hash + size) is already in progress, its temp file and
    /// received offset are kept and the transfer continues from
    /// there. The offset is clamped to the temp file's actual length
    /// on disk — the receiver never trusts its own counter over
    /// what is provably on disk — and a temp file that is longer
    /// than the counter (a failed append wrote part of a chunk) is
    /// truncated back to the counter first. A different version, or
    /// a temp file that vanished, restarts from 0 as before.
    pub fn on_remote_meta(&mut self, peer_id: &str, entry: &FileEntry) -> MetaDecision {
        if !validate_rel_path(&entry.path) {
            return MetaDecision::Ignore;
        }
        if entry.size > MAX_FILE_BYTES {
            return MetaDecision::Ignore;
        }
        if let Some(local) = self.local.get(&entry.path).cloned() {
            match classify(&self.agreed, &local, entry) {
                VersionRelation::Same
                | VersionRelation::RemoteUnchanged
                | VersionRelation::StaleAncestor => {
                    return MetaDecision::Ignore;
                }
                VersionRelation::RemoteChanged | VersionRelation::Diverged => {}
            }
        }
        let key = (peer_id.to_string(), entry.path.clone());
        if let Some(inc) = self.incoming.get(&key) {
            if inc.entry.hash == entry.hash && inc.entry.size == entry.size {
                match std::fs::metadata(&inc.tmp_path).map(|m| m.len()) {
                    Ok(actual) => {
                        let resume_from = inc.received.min(actual).min(entry.size);
                        if actual > resume_from {
                            // Temp file longer than the received
                            // count: truncate it back so the next
                            // chunk lands at the right offset
                            // instead of after garbage bytes.
                            if let Ok(f) =
                                std::fs::OpenOptions::new().write(true).open(&inc.tmp_path)
                            {
                                let _ = f.set_len(resume_from);
                            }
                        }
                        if let Some(inc) = self.incoming.get_mut(&key) {
                            inc.received = resume_from;
                        }
                        return MetaDecision::Start { resume_from };
                    }
                    Err(_) => {
                        // Temp file vanished: fall through to a
                        // fresh start below (it recreates the file).
                    }
                }
            }
        }
        // (Re)start the transfer: fresh temp file, offset 0.
        let tmp_path = self.tmp_path(peer_id, &entry.path);
        let _ = std::fs::create_dir_all(self.root.join(FILE_TMP_DIR));
        if std::fs::File::create(&tmp_path).is_err() {
            return MetaDecision::Ignore;
        }
        self.incoming.insert(
            key,
            IncomingFile {
                entry: entry.clone(),
                received: 0,
                tmp_path,
            },
        );
        MetaDecision::Start { resume_from: 0 }
    }

    /// The byte offset a re-send of `path` from `peer_id` should
    /// resume from (Phase 2, #10): the retained received count of
    /// the in-progress transfer for the version the peer's manifest
    /// actually lists, clamped to the temp file's actual length on
    /// disk and to the file size. 0 when there is nothing resumable
    /// — no transfer in progress, a different version, or a temp
    /// file that is gone. The desktop puts this in the FileRequest
    /// envelope; the sender clamps it again on its side, and the
    /// receiver re-validates every chunk's offset against its own
    /// counter, so a peer-supplied offset can never corrupt a file.
    pub fn resume_offset(&self, peer_id: &str, path: &str) -> u64 {
        let key = (peer_id.to_string(), path.to_string());
        let Some(inc) = self.incoming.get(&key) else {
            return 0;
        };
        let remote_matches = self
            .remote
            .get(peer_id)
            .and_then(|m| m.get(path))
            .is_some_and(|e| e.hash == inc.entry.hash && e.size == inc.entry.size);
        if !remote_matches {
            return 0;
        }
        let actual = std::fs::metadata(&inc.tmp_path)
            .map(|m| m.len())
            .unwrap_or(0);
        inc.received.min(actual).min(inc.entry.size)
    }

    /// A FileChunk arrived: append it when the offset matches, else
    /// abort the chunk (the transfer state and its temp file are
    /// RETAINED — Phase 2, #10 — so the next FileMeta resumes from
    /// the retained offset instead of restarting from 0).
    ///
    /// Two special cases: a chunk at offset 0 while bytes were
    /// already received means the sender restarted from 0 anyway
    /// (an old peer that ignored the resume offset in FileRequest,
    /// or a fresh re-send) — the temp file is truncated and the new
    /// stream is taken from the start. And a failed append truncates
    /// the temp file back to the received count first, so a partial
    /// chunk write cannot leave garbage bytes after the valid prefix.
    /// Completion still requires the full hash check in
    /// on_remote_done, so none of this can commit a corrupt file.
    pub fn on_remote_chunk(
        &mut self,
        peer_id: &str,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> ChunkDecision {
        let key = (peer_id.to_string(), path.to_string());
        let (tmp_path, mut received, size) = {
            let Some(inc) = self.incoming.get(&key) else {
                return ChunkDecision::Aborted;
            };
            (inc.tmp_path.clone(), inc.received, inc.entry.size)
        };
        // An oversize chunk is invalid whatever the offset says
        // (checked_add: a peer-supplied offset near u64::MAX must
        // not wrap around the check).
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > size)
        {
            return ChunkDecision::Aborted;
        }
        if offset == 0 && received > 0 {
            // Sender restarted from 0: truncate and take the new
            // stream from the start.
            if std::fs::File::create(&tmp_path).is_err() {
                return ChunkDecision::Aborted;
            }
            if let Some(inc) = self.incoming.get_mut(&key) {
                inc.received = 0;
            }
            received = 0;
        } else if offset != received {
            return ChunkDecision::Aborted;
        }
        let ok = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp_path)?;
            f.write_all(data)?;
            Ok(())
        })();
        if ok.is_err() {
            // A failed write_all may have written part of the chunk:
            // truncate the temp file back to the received count so
            // the prefix stays valid for the next resume.
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&tmp_path) {
                let _ = f.set_len(received);
            }
            return ChunkDecision::Aborted;
        }
        if let Some(inc) = self.incoming.get_mut(&key) {
            inc.received += data.len() as u64;
        }
        ChunkDecision::Appended
    }

    /// A FileDone arrived: verify size + hash, then atomically rename
    /// the temp file into place and stamp the sender's mtime. When
    /// the local file diverged from the remote version since both
    /// sides agreed (simultaneous edit, judged against the CURRENT
    /// disk file — the user may have edited it while the transfer
    /// was in flight), the local version is first preserved as a
    /// conflict file and the commit reports CommittedWithConflict.
    /// A transfer that turns out to be a stale ancestor is dropped
    /// rather than resurrecting old content.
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
        // Conflict check, against the current disk file (see
        // current_local): a divergence means the remote version
        // still wins the main path, but the local version must be
        // preserved first. Fail closed when the preserve copy
        // fails — never overwrite a local edit we could not save.
        let now_ms = crate::now_ms();
        let mut conflict_path: Option<String> = None;
        if let Some(current) = self.current_local(&entry.path) {
            match classify(&self.agreed, &current, entry) {
                VersionRelation::Same | VersionRelation::RemoteChanged => {}
                VersionRelation::RemoteUnchanged | VersionRelation::StaleAncestor => {
                    // The transfer started before we agreed on newer
                    // content (or the peer still holds the agreed
                    // content while we moved on): drop it. The next
                    // manifest exchange re-drives the file from the
                    // side that actually holds the newer version.
                    crate::diag(format!(
                        "dropping stale transfer for {}: local copy changed since agreement",
                        entry.path
                    ));
                    let _ = std::fs::remove_file(&inc.tmp_path);
                    return DoneDecision::Mismatch;
                }
                VersionRelation::Diverged => match self.preserve_conflict(&entry.path, now_ms) {
                    Ok(Some(p)) => conflict_path = Some(p),
                    Ok(None) => {
                        // Local file vanished mid-transfer: nothing
                        // to preserve, commit the remote version.
                    }
                    Err(e) => {
                        crate::diag(format!("conflict preserve failed for {}: {e}", entry.path));
                        let _ = std::fs::remove_file(&inc.tmp_path);
                        return DoneDecision::Mismatch;
                    }
                },
            }
        }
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
        self.record_agreed(entry);
        self.tombstones.remove(&entry.path);
        self.files_synced += 1;
        match conflict_path {
            Some(cp) => {
                self.record_conflict(&entry.path, cp.clone(), ConflictKind::Edit, now_ms);
                DoneDecision::CommittedWithConflict { conflict_path: cp }
            }
            None => DoneDecision::Committed,
        }
    }

    /// A FileDelete arrived: delete our copy when it is unchanged
    /// since both sides agreed on it. When our copy was modified
    /// since agreement (or we created it independently — no
    /// agreement exists for the path), the local version is first
    /// preserved as a conflict file and the delete is then applied:
    /// a remote delete never silently discards a local edit.
    /// `deleted_ms` no longer decides the outcome — agreement does,
    /// so a skewed clock cannot delete a just-edited file — but the
    /// parameter stays: the peer's delete timestamp is still part
    /// of the wire message.
    pub fn on_remote_delete(&mut self, path: &str, _deleted_ms: u64) -> DeleteOutcome {
        if !validate_rel_path(path) {
            return DeleteOutcome::NotFound;
        }
        let Some(local) = self.local.get(path).cloned() else {
            return DeleteOutcome::NotFound;
        };
        // Modified since agreement, or created independently with no
        // agreement at all: divergence, preserve before deleting.
        let diverged = match self.agreed.get(path).and_then(|h| h.last()) {
            Some(latest) => local.hash != latest.hash,
            None => true,
        };
        if !diverged {
            let full = match join_under(&self.root, path) {
                Ok(p) => p,
                Err(_) => return DeleteOutcome::NotFound,
            };
            let _ = std::fs::remove_file(&full);
            self.local.remove(path);
            return DeleteOutcome::Deleted;
        }
        let now_ms = crate::now_ms();
        match self.preserve_conflict(path, now_ms) {
            Ok(Some(cp)) => {
                let full = match join_under(&self.root, path) {
                    Ok(p) => p,
                    Err(_) => return DeleteOutcome::NotFound,
                };
                let _ = std::fs::remove_file(&full);
                self.local.remove(path);
                self.record_conflict(path, cp.clone(), ConflictKind::Delete, now_ms);
                DeleteOutcome::ConflictDeleted { conflict_path: cp }
            }
            Ok(None) => {
                // File already gone from disk: just drop the entry.
                self.local.remove(path);
                DeleteOutcome::Deleted
            }
            Err(e) => {
                // Fail closed: never delete a local edit we could
                // not preserve. The next manifest exchange re-drives
                // the delete once the disk problem is fixed.
                crate::diag(format!("conflict preserve failed for {path}: {e}"));
                DeleteOutcome::PreserveFailed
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
        write_bytes(root, rel, content.as_bytes())
    }

    fn write_bytes(root: &Path, rel: &str, content: &[u8]) -> FileEntry {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        let meta = std::fs::metadata(&full).unwrap();
        FileEntry {
            path: rel.to_string(),
            size: meta.len(),
            hash: hash_file(&full).unwrap(),
            mtime_ms: mtime_ms(&meta),
        }
    }

    /// A FileEntry for content that lives on the peer (never written
    /// to our disk): hash + size from the bytes, mtime as given —
    /// which is how a skewed peer clock is simulated in tests.
    fn entry_for(path: &str, content: &[u8], mtime_ms: u64) -> FileEntry {
        let mut h = Sha256::new();
        h.update(content);
        FileEntry {
            path: path.to_string(),
            size: content.len() as u64,
            hash: crate::device::hex_encode(&h.finalize()),
            mtime_ms,
        }
    }

    /// Drive one full incoming transfer (meta + single chunk + done).
    fn receive(
        eng: &mut FileEngine,
        peer: &str,
        entry: &FileEntry,
        content: &[u8],
    ) -> DoneDecision {
        assert_eq!(
            eng.on_remote_meta(peer, entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk(peer, &entry.path, 0, content),
            ChunkDecision::Appended
        );
        eng.on_remote_done(peer, entry)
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
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
        // Wrong offset aborts.
        assert_eq!(
            eng.on_remote_chunk("peer", "sub/f.txt", 5, b"xxxxx"),
            ChunkDecision::Aborted
        );
        // Restart and deliver correctly, in two chunks.
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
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
    fn remote_delete_preserves_local_edit_as_conflict() {
        // No agreement yet (file created locally, never synced):
        // a remote delete preserves the local version as a conflict
        // file instead of silently discarding it — even when the
        // delete is stamped OLDER than our copy's mtime (the old
        // mtime rule would have kept the file and resurrected it on
        // the peer; agreement, not mtime, decides now).
        let root = tmp_root();
        let entry = write_file(&root, "k.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan([(entry.path.clone(), entry.clone())].into(), 1000);
        match eng.on_remote_delete("k.txt", entry.mtime_ms - 1000) {
            DeleteOutcome::ConflictDeleted { conflict_path } => {
                assert!(is_conflict_file(&conflict_path));
                assert!(conflict_path.contains("MacBook"));
                assert_eq!(std::fs::read(root.join(&conflict_path)).unwrap(), b"v1");
            }
            other => panic!("expected ConflictDeleted, got {other:?}"),
        }
        assert!(!root.join("k.txt").exists());
        assert_eq!(eng.conflicts, 1);
        assert_eq!(
            eng.latest_conflict.as_ref().unwrap().kind,
            ConflictKind::Delete
        );
        assert_eq!(
            eng.latest_conflict.as_ref().unwrap().path,
            "k.txt".to_string()
        );
    }

    #[test]
    fn remote_delete_of_agreed_file_is_plain() {
        // Both sides agreed on the content (same entry seen in a
        // peer manifest): the remote delete applies with no
        // conflict file, whatever its timestamp says.
        let root = tmp_root();
        let entry = write_file(&root, "k.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan([(entry.path.clone(), entry.clone())].into(), 1000);
        assert!(eng
            .on_remote_manifest("peer", vec![entry.clone()])
            .is_empty());
        assert_eq!(
            eng.on_remote_delete("k.txt", entry.mtime_ms + 1000),
            DeleteOutcome::Deleted
        );
        assert!(!root.join("k.txt").exists());
        assert_eq!(eng.conflicts, 0);
        assert_eq!(
            eng.on_remote_delete("nope.txt", 9999),
            DeleteOutcome::NotFound
        );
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

    #[test]
    fn conflict_file_naming() {
        // Shape only: the stamp is local time, so the test pins the
        // structure, not the clock.
        let name = conflict_file_name("notes.txt", "MacBook Pro", 1_765_066_923_000, None);
        assert!(name.starts_with("notes (conflict, MacBook Pro, "));
        assert!(name.ends_with(").txt"));
        assert!(is_conflict_file(&name));
        assert!(validate_rel_path(&name));
        assert!(!is_conflict_file("notes.txt"));
        // No extension, subdirectory, multi-dot stem, dotfile.
        let n2 = conflict_file_name("sub/archive.tar.gz", "WinPC", 1_765_066_923_000, None);
        assert!(n2.starts_with("sub/archive.tar (conflict, WinPC, "));
        assert!(n2.ends_with(").gz"));
        assert!(validate_rel_path(&n2));
        let n3 = conflict_file_name(".gitignore", "Mac", 1_765_066_923_000, None);
        assert!(n3.starts_with(".gitignore (conflict, Mac, "));
        assert!(validate_rel_path(&n3));
        // Illegal device characters are sanitized; empty device
        // falls back to "device"; counter suffix goes before the
        // extension.
        let n4 = conflict_file_name("f.txt", "Mac/Book:Pro", 1_765_066_923_000, None);
        assert!(n4.contains("(conflict, Mac-Book-Pro, "));
        assert!(!n4.contains("Mac/Book"));
        let n5 = conflict_file_name("f.txt", "", 1_765_066_923_000, None);
        assert!(n5.contains("(conflict, device, "));
        let n6 = conflict_file_name("f.txt", "Mac", 1_765_066_923_000, Some(2));
        assert!(n6.contains(") (2).txt"));
        assert_ne!(
            conflict_file_name("f.txt", "Mac", 1_765_066_923_000, None),
            n6
        );
    }

    #[test]
    fn simultaneous_edit_preserves_local_as_conflict_and_converges() {
        let root_a = tmp_root();
        let root_b = tmp_root();
        let mut eng_a = FileEngine::new(root_a.clone());
        let mut eng_b = FileEngine::new(root_b.clone());
        eng_a.set_device_name("MacBook".to_string());
        eng_b.set_device_name("WinPC".to_string());

        // Both start with the same file.
        write_file(&root_a, "notes.txt", "v0");
        write_file(&root_b, "notes.txt", "v0");
        let (m_a, _) = scan_dir(&root_a, None).unwrap();
        let (m_b, _) = scan_dir(&root_b, None).unwrap();
        eng_a.on_local_scan(m_a.clone(), 1000);
        eng_b.on_local_scan(m_b.clone(), 1000);
        // Exchange manifests: identical content -> agreement recorded.
        assert!(eng_a
            .on_remote_manifest("b", m_b.values().cloned().collect())
            .is_empty());
        assert!(eng_b
            .on_remote_manifest("a", m_a.values().cloned().collect())
            .is_empty());

        // Simultaneous edits, different content — and different
        // sizes, so the scanner's (size, mtime) hash reuse cannot
        // mistake the rewrite for no change when both writes land
        // in the same millisecond.
        write_file(&root_a, "notes.txt", "A edit, longer");
        let vb = write_file(&root_b, "notes.txt", "B edit");
        let (m_a2, _) = scan_dir(&root_a, Some(&m_a)).unwrap();
        let (m_b2, _) = scan_dir(&root_b, Some(&m_b)).unwrap();
        eng_a.on_local_scan(m_a2.clone(), 2000);
        eng_b.on_local_scan(m_b2.clone(), 2000);

        // A learns B's version: diverged -> download.
        let actions = eng_a.on_remote_manifest("b", m_b2.values().cloned().collect());
        assert_eq!(
            actions,
            vec![RemoteAction::Download("notes.txt".to_string())]
        );
        // A receives B's version: the local A edit is preserved as
        // a conflict file, B's version takes the main path.
        let entry_b = entry_for("notes.txt", b"B edit", vb.mtime_ms);
        let conflict_path = match receive(&mut eng_a, "b", &entry_b, b"B edit") {
            DoneDecision::CommittedWithConflict { conflict_path } => conflict_path,
            other => panic!("expected CommittedWithConflict, got {other:?}"),
        };
        assert!(is_conflict_file(&conflict_path));
        assert!(conflict_path.contains("MacBook"));
        assert_eq!(
            std::fs::read(root_a.join(&conflict_path)).unwrap(),
            b"A edit, longer"
        );
        assert_eq!(std::fs::read(root_a.join("notes.txt")).unwrap(), b"B edit");
        assert_eq!(eng_a.conflicts, 1);
        let latest = eng_a.latest_conflict.clone().unwrap();
        assert_eq!(latest.path, "notes.txt");
        assert_eq!(latest.conflict_path, conflict_path);
        assert_eq!(latest.kind, ConflictKind::Edit);

        // A's next scan picks the conflict file up as a new file to
        // sync — that is how the loser's version reaches the other
        // end.
        let (m_a3, _) = scan_dir(&root_a, Some(&m_a2)).unwrap();
        let changes = eng_a.on_local_scan(m_a3.clone(), 3000);
        assert!(changes
            .iter()
            .any(|c| matches!(c, LocalChange::Upsert(e) if is_conflict_file(&e.path))));
        // B learns A's new state: the main file agrees, the
        // conflict file downloads.
        let actions = eng_b.on_remote_manifest("a", m_a3.values().cloned().collect());
        assert_eq!(actions.len(), 1);
        let RemoteAction::Download(p) = &actions[0] else {
            panic!("expected one Download, got {actions:?}")
        };
        assert!(is_conflict_file(p));
        let conflict_entry = m_a3.get(p).unwrap().clone();
        let conflict_content = std::fs::read(root_a.join(&conflict_entry.path)).unwrap();
        assert_eq!(
            receive(&mut eng_b, "a", &conflict_entry, &conflict_content),
            DoneDecision::Committed
        );

        // Converged: another full manifest exchange + rescan is
        // quiet on both sides — the conflict file does not loop.
        let (m_a4, _) = scan_dir(&root_a, Some(&m_a3)).unwrap();
        assert!(eng_a.on_local_scan(m_a4.clone(), 4000).is_empty());
        let (m_b4, _) = scan_dir(&root_b, Some(&m_b2)).unwrap();
        assert!(eng_b.on_local_scan(m_b4.clone(), 4000).is_empty());
        assert!(eng_a
            .on_remote_manifest("b", m_b4.values().cloned().collect())
            .is_empty());
        assert!(eng_b
            .on_remote_manifest("a", m_a4.values().cloned().collect())
            .is_empty());
        // Both ends hold the winner AND the loser's conflict file.
        assert_eq!(std::fs::read(root_b.join("notes.txt")).unwrap(), b"B edit");
        assert_eq!(
            std::fs::read(root_b.join(&conflict_entry.path)).unwrap(),
            b"A edit, longer"
        );
    }

    #[test]
    fn one_sided_edit_with_skewed_clock_still_syncs() {
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan([(v0.path.clone(), v0.clone())].into(), 1000);
        // Agreement on v0 via a peer manifest listing the same content.
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        // The peer edits the file, but its clock is 5 minutes behind:
        // the remote mtime is OLDER than our local mtime. The old
        // mtime-LWW code would ignore this and the peer's edit would
        // later be overwritten; agreement-based sync takes it (only
        // the remote side changed since agreement).
        let content = b"v1 from peer";
        let remote = entry_for("f.txt", content, v0.mtime_ms - 300_000);
        assert_eq!(
            eng.on_remote_manifest("peer", vec![remote.clone()]),
            vec![RemoteAction::Download("f.txt".to_string())]
        );
        assert_eq!(
            receive(&mut eng, "peer", &remote, content),
            DoneDecision::Committed
        );
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), content);
        assert_eq!(eng.conflicts, 0);
    }

    #[test]
    fn stale_ancestor_manifest_and_meta_are_ignored() {
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan([(v0.path.clone(), v0.clone())].into(), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        // Peer sends a newer version; we take it.
        let v1_content = b"v1";
        let v1 = entry_for("f.txt", v1_content, v0.mtime_ms + 1000);
        assert_eq!(
            receive(&mut eng, "peer", &v1, v1_content),
            DoneDecision::Committed
        );
        // A delayed manifest listing the old v0 arrives: ignored,
        // never resurrected over v1. Same for a re-sent FileMeta.
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        assert_eq!(eng.on_remote_meta("peer", &v0), MetaDecision::Ignore);
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), v1_content);
    }

    #[test]
    fn meta_starts_diverged_transfer_even_when_remote_mtime_is_older() {
        // Both sides edited; the peer's clock is behind, so its
        // mtime is older — the old mtime gate would have ignored it.
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan([(v0.path.clone(), v0.clone())].into(), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        write_file(&root, "f.txt", "local edit");
        let mut prev = BTreeMap::new();
        prev.insert(v0.path.clone(), v0.clone());
        let (m, _) = scan_dir(&root, Some(&prev)).unwrap();
        eng.on_local_scan(m, 2000);
        let remote = entry_for("f.txt", b"peer edit", v0.mtime_ms - 300_000);
        assert_eq!(
            eng.on_remote_meta("peer", &remote),
            MetaDecision::Start { resume_from: 0 }
        );
    }

    #[test]
    fn local_edit_during_transfer_is_preserved() {
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan([(v0.path.clone(), v0.clone())].into(), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        // Peer sends v1; the transfer starts while local is still v0...
        let v1_content = b"v1 from peer";
        let v1 = entry_for("f.txt", v1_content, v0.mtime_ms + 1000);
        assert_eq!(
            eng.on_remote_meta("peer", &v1),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.txt", 0, v1_content),
            ChunkDecision::Appended
        );
        // ...but the user edits the file on disk before FileDone
        // lands. No rescan runs: the engine's manifest still says
        // v0, so the commit must notice the disk moved, not the
        // stale entry.
        write_file(&root, "f.txt", "local mid-transfer edit");
        match eng.on_remote_done("peer", &v1) {
            DoneDecision::CommittedWithConflict { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"local mid-transfer edit"
                );
            }
            other => panic!("expected CommittedWithConflict, got {other:?}"),
        }
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), v1_content);
    }

    #[test]
    fn repeated_conflicts_keep_both_versions() {
        let root_a = tmp_root();
        let root_b = tmp_root();
        let mut eng_a = FileEngine::new(root_a.clone());
        let mut eng_b = FileEngine::new(root_b.clone());
        eng_a.set_device_name("MacBook".to_string());
        eng_b.set_device_name("WinPC".to_string());
        write_file(&root_a, "f.txt", "v0");
        write_file(&root_b, "f.txt", "v0");
        let (m_a, _) = scan_dir(&root_a, None).unwrap();
        let (m_b, _) = scan_dir(&root_b, None).unwrap();
        eng_a.on_local_scan(m_a.clone(), 1000);
        eng_b.on_local_scan(m_b.clone(), 1000);
        assert!(eng_a
            .on_remote_manifest("b", m_b.values().cloned().collect())
            .is_empty());
        assert!(eng_b
            .on_remote_manifest("a", m_a.values().cloned().collect())
            .is_empty());

        let mut conflict_paths = Vec::new();
        for round in 0..2 {
            // Both sides edit again (round 2 starts from the round-1
            // winner on both ends). Contents grow each round so the
            // scanner's (size, mtime) hash reuse can never mistake
            // the rewrite for no change.
            let local_content = format!("A round {}{}", round, "x".repeat(round));
            let remote_content = format!("B round {}{}", round, "y".repeat(round));
            write_file(&root_a, "f.txt", &local_content);
            let vb = write_file(&root_b, "f.txt", &remote_content);
            let (m_a2, _) = scan_dir(&root_a, None).unwrap();
            let (m_b2, _) = scan_dir(&root_b, None).unwrap();
            eng_a.on_local_scan(m_a2.clone(), 2000 + round as u64 * 1000);
            eng_b.on_local_scan(m_b2.clone(), 2000 + round as u64 * 1000);
            assert_eq!(
                eng_a.on_remote_manifest("b", m_b2.values().cloned().collect()),
                vec![RemoteAction::Download("f.txt".to_string())]
            );
            let entry_b = entry_for("f.txt", remote_content.as_bytes(), vb.mtime_ms);
            match receive(&mut eng_a, "b", &entry_b, remote_content.as_bytes()) {
                DoneDecision::CommittedWithConflict { conflict_path } => {
                    assert_eq!(
                        std::fs::read(root_a.join(&conflict_path)).unwrap(),
                        local_content.as_bytes()
                    );
                    conflict_paths.push(conflict_path);
                }
                other => {
                    panic!("round {round}: expected CommittedWithConflict, got {other:?}")
                }
            }
            // B learns A's new state (main file + the new conflict
            // file) so the next round starts agreed.
            let (m_a3, _) = scan_dir(&root_a, None).unwrap();
            eng_a.on_local_scan(m_a3.clone(), 3000 + round as u64 * 1000);
            for action in eng_b.on_remote_manifest("a", m_a3.values().cloned().collect()) {
                let RemoteAction::Download(p) = action else {
                    panic!("expected Download, got {action:?}")
                };
                let entry = m_a3.get(&p).unwrap().clone();
                let content = std::fs::read(root_a.join(&p)).unwrap();
                assert_eq!(
                    receive(&mut eng_b, "a", &entry, &content),
                    DoneDecision::Committed
                );
            }
        }
        // Two conflicts, two distinct files, both preserved — the
        // second never overwrote the first, even if both happened
        // within the same second (counter suffix).
        assert_eq!(conflict_paths.len(), 2);
        assert_ne!(conflict_paths[0], conflict_paths[1]);
        assert!(root_a.join(&conflict_paths[0]).exists());
        assert!(root_a.join(&conflict_paths[1]).exists());
        assert_eq!(
            std::fs::read(root_a.join(&conflict_paths[0])).unwrap(),
            b"A round 0"
        );
        assert_eq!(
            std::fs::read(root_a.join(&conflict_paths[1])).unwrap(),
            b"A round 1x"
        );
        assert_eq!(eng_a.conflicts, 2);
    }

    #[test]
    fn large_file_conflict_preserves_content() {
        // 5 MiB each side: the preserve copy must stream, not
        // buffer the whole file, and the conflict file must hash
        // exactly like the local original. The local side edits
        // after agreement, so the peer's version genuinely diverges.
        let root = tmp_root();
        let local_big: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let local_entry = write_bytes(&root, "big.bin", &local_big);
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan(
            [(local_entry.path.clone(), local_entry.clone())].into(),
            1000,
        );
        assert!(eng
            .on_remote_manifest("peer", vec![local_entry.clone()])
            .is_empty());
        // Local edit after agreement (rewriting 5 MiB moves the
        // mtime, so the rescan re-hashes instead of reusing).
        let local_edit: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 241 + 7) as u8).collect();
        let edited_entry = write_bytes(&root, "big.bin", &local_edit);
        let (m, _) = scan_dir(
            &root,
            Some(&[(local_entry.path.clone(), local_entry.clone())].into()),
        )
        .unwrap();
        eng.on_local_scan(m, 2000);
        assert_eq!(edited_entry.hash, eng.local_entry("big.bin").unwrap().hash);
        let peer_big: Vec<u8> = (0..5 * 1024 * 1024)
            .map(|i| (255 - i % 251) as u8)
            .collect();
        let remote = entry_for("big.bin", &peer_big, local_entry.mtime_ms + 1000);
        match receive(&mut eng, "peer", &remote, &peer_big) {
            DoneDecision::CommittedWithConflict { conflict_path } => {
                assert_eq!(
                    hash_file(&root.join(&conflict_path)).unwrap(),
                    edited_entry.hash
                );
            }
            other => panic!("expected CommittedWithConflict, got {other:?}"),
        }
        assert_eq!(hash_file(&root.join("big.bin")).unwrap(), remote.hash);
    }

    /// Drive an incoming transfer in `chunk` pieces, stopping after
    /// `stop_after` bytes to simulate an interruption (disconnect /
    /// timeout), then re-drive the FileMeta and the rest.
    fn receive_partial(
        eng: &mut FileEngine,
        peer: &str,
        entry: &FileEntry,
        content: &[u8],
        chunk: usize,
        stop_after: usize,
    ) -> MetaDecision {
        assert_eq!(
            eng.on_remote_meta(peer, entry),
            MetaDecision::Start { resume_from: 0 }
        );
        let mut offset = 0usize;
        while offset < stop_after {
            let end = (offset + chunk).min(stop_after);
            assert_eq!(
                eng.on_remote_chunk(peer, &entry.path, offset as u64, &content[offset..end]),
                ChunkDecision::Appended
            );
            offset = end;
        }
        eng.on_remote_meta(peer, entry)
    }

    #[test]
    fn interrupted_transfer_resumes_from_half() {
        // 1 MiB in 100 KiB chunks, interrupted at 50%: the second
        // FileMeta resumes from 512 KiB, not 0, and the committed
        // file is byte-identical.
        let root = tmp_root();
        let content: Vec<u8> = (0..1024 * 1024).map(|i| (i % 253) as u8).collect();
        let entry = entry_for("f.bin", &content, 5000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            receive_partial(&mut eng, "peer", &entry, &content, 100 * 1024, 512 * 1024),
            MetaDecision::Start {
                resume_from: 512 * 1024
            }
        );
        let mut offset = 512 * 1024;
        while offset < content.len() {
            let end = (offset + 100 * 1024).min(content.len());
            assert_eq!(
                eng.on_remote_chunk("peer", "f.bin", offset as u64, &content[offset..end]),
                ChunkDecision::Appended
            );
            offset = end;
        }
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), content);
    }

    #[test]
    fn ninety_percent_interrupted_transfer_resumes() {
        // The headline #10 case: a transfer interrupted at 90%
        // resumes from ~90%, not 0 — only the last 10% crosses the
        // wire again.
        let root = tmp_root();
        let content: Vec<u8> = (0..1_000_000).map(|i| (i % 251) as u8).collect();
        let entry = entry_for("big.bin", &content, 5000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            receive_partial(&mut eng, "peer", &entry, &content, 100_000, 900_000),
            MetaDecision::Start {
                resume_from: 900_000
            }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "big.bin", 900_000, &content[900_000..]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("big.bin")).unwrap(), content);
    }

    #[test]
    fn aborted_chunk_retains_temp_file_and_resumes() {
        // A chunk with the wrong offset aborts the chunk but keeps
        // the temp file and the transfer: the next FileMeta resumes
        // from the retained offset instead of restarting.
        let root = tmp_root();
        let content = b"0123456789abcdefghij";
        let entry = entry_for("f.bin", content, 5000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            eng.on_remote_manifest("peer", vec![entry.clone()]),
            vec![RemoteAction::Download("f.bin".to_string())]
        );
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 0, &content[..10]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.resume_offset("peer", "f.bin"), 10);
        // Wrong offset (5 != 10): aborted, but nothing is lost.
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 5, b"xxxxx"),
            ChunkDecision::Aborted
        );
        assert_eq!(eng.resume_offset("peer", "f.bin"), 10);
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 10 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 10, &content[10..]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), content);
        assert_eq!(eng.resume_offset("peer", "f.bin"), 0);
    }

    #[test]
    fn old_sender_restart_from_zero_is_accepted() {
        // An old peer ignores the resume offset and re-sends from
        // 0: the first chunk at offset 0 truncates the temp file
        // and the new stream is taken from the start — the transfer
        // still completes, from 0, as before.
        let root = tmp_root();
        let content: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let entry = entry_for("f.bin", &content, 5000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            receive_partial(&mut eng, "peer", &entry, &content, 50_000, 100_000),
            MetaDecision::Start {
                resume_from: 100_000
            }
        );
        // Old sender: same bytes, from 0.
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 0, &content[..50_000]),
            ChunkDecision::Appended
        );
        let mut offset = 50_000;
        while offset < content.len() {
            let end = (offset + 50_000).min(content.len());
            assert_eq!(
                eng.on_remote_chunk("peer", "f.bin", offset as u64, &content[offset..end]),
                ChunkDecision::Appended
            );
            offset = end;
        }
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        // Truncation happened: the file is exactly the content, not
        // the old 100 KiB prefix plus a full copy.
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), content);
    }

    #[test]
    fn resume_with_new_version_restarts_from_zero() {
        // The peer edited the file mid-transfer: the new FileMeta
        // carries a different hash, so the partial temp file is
        // discarded and the new version starts from 0 — a resume
        // must never mix bytes from two versions.
        let root = tmp_root();
        let v1: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        let v2: Vec<u8> = (0..120_000).map(|i| (255 - i % 251) as u8).collect();
        let e1 = entry_for("f.bin", &v1, 5000);
        let e2 = entry_for("f.bin", &v2, 6000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            receive_partial(&mut eng, "peer", &e1, &v1, 50_000, 50_000),
            MetaDecision::Start {
                resume_from: 50_000
            }
        );
        assert_eq!(
            eng.on_remote_meta("peer", &e2),
            MetaDecision::Start { resume_from: 0 }
        );
        let mut offset = 0usize;
        while offset < v2.len() {
            let end = (offset + 50_000).min(v2.len());
            assert_eq!(
                eng.on_remote_chunk("peer", "f.bin", offset as u64, &v2[offset..end]),
                ChunkDecision::Appended
            );
            offset = end;
        }
        assert_eq!(eng.on_remote_done("peer", &e2), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), v2);
    }

    #[test]
    fn resume_offset_needs_a_matching_manifest_entry() {
        // The offset is only offered for the version the peer's
        // manifest actually lists: without a manifest, or with a
        // manifest listing a different version, the answer is 0.
        let root = tmp_root();
        let content = b"0123456789abcdefghij";
        let entry = entry_for("f.bin", content, 5000);
        let other = entry_for("f.bin", b"different content here", 6000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 0, &content[..10]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.resume_offset("peer", "f.bin"), 0);
        eng.on_remote_manifest("peer", vec![other]);
        assert_eq!(eng.resume_offset("peer", "f.bin"), 0);
        eng.on_remote_manifest("peer", vec![entry.clone()]);
        assert_eq!(eng.resume_offset("peer", "f.bin"), 10);
    }

    #[test]
    fn resume_clamps_to_temp_file_length() {
        // The temp file was truncated externally to 25% while the
        // counter said 50%: the resume offset follows what is
        // provably on disk, and the re-sent bytes fill the rest.
        let root = tmp_root();
        let content: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let entry = entry_for("f.bin", &content, 5000);
        let mut eng = FileEngine::new(root.clone());
        assert_eq!(
            receive_partial(&mut eng, "peer", &entry, &content, 50_000, 100_000),
            MetaDecision::Start {
                resume_from: 100_000
            }
        );
        // Externally truncate the single .part file to 50 KiB.
        let tmp = root.join(FILE_TMP_DIR);
        let part = std::fs::read_dir(&tmp)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
        f.set_len(50_000).unwrap();
        drop(f);
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start {
                resume_from: 50_000
            }
        );
        let mut offset = 50_000;
        while offset < content.len() {
            let end = (offset + 50_000).min(content.len());
            assert_eq!(
                eng.on_remote_chunk("peer", "f.bin", offset as u64, &content[offset..end]),
                ChunkDecision::Appended
            );
            offset = end;
        }
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), content);
    }

    #[test]
    fn resume_composes_with_conflict() {
        // Resume and conflict preservation compose: an interrupted
        // transfer of a diverged file still preserves the local
        // version as a conflict file at commit time.
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan([(v0.path.clone(), v0.clone())].into(), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        // Local edit after agreement, then the peer's version
        // arrives — interrupted halfway, then resumed.
        write_file(&root, "f.txt", "local edit, longer");
        let mut prev = BTreeMap::new();
        prev.insert(v0.path.clone(), v0.clone());
        let (m, _) = scan_dir(&root, Some(&prev)).unwrap();
        eng.on_local_scan(m, 2000);
        let remote_content = b"peer edit, longer still";
        let remote = entry_for("f.txt", remote_content, v0.mtime_ms + 1000);
        assert_eq!(
            receive_partial(&mut eng, "peer", &remote, remote_content, 10, 10),
            MetaDecision::Start { resume_from: 10 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.txt", 10, &remote_content[10..]),
            ChunkDecision::Appended
        );
        match eng.on_remote_done("peer", &remote) {
            DoneDecision::CommittedWithConflict { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"local edit, longer"
                );
            }
            other => panic!("expected CommittedWithConflict, got {other:?}"),
        }
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), remote_content);
        assert_eq!(eng.conflicts, 1);
    }

    #[test]
    fn manifest_resend_after_interruption_resumes() {
        // The 60 s manifest cadence is the retry mechanism: after an
        // interruption it must re-drive the transfer from the
        // retained offset, not from 0. Drives the whole loop the way
        // the desktop does: manifest -> Download -> resume_offset
        // -> FileMeta -> chunks -> FileDone.
        let root = tmp_root();
        let content: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        let entry = entry_for("f.bin", &content, 5000);
        let mut eng = FileEngine::new(root.clone());
        // First manifest: fresh download.
        assert_eq!(
            eng.on_remote_manifest("peer", vec![entry.clone()]),
            vec![RemoteAction::Download("f.bin".to_string())]
        );
        assert_eq!(eng.resume_offset("peer", "f.bin"), 0);
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 0, &content[..150_000]),
            ChunkDecision::Appended
        );
        // Connection drops here: no engine call at all, the state
        // just sits. The next manifest re-drives the download...
        assert_eq!(
            eng.on_remote_manifest("peer", vec![entry.clone()]),
            vec![RemoteAction::Download("f.bin".to_string())]
        );
        // ...and the FileRequest it triggers carries the retained
        // offset, so the re-sent FileMeta resumes from 150 KiB.
        assert_eq!(eng.resume_offset("peer", "f.bin"), 150_000);
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start {
                resume_from: 150_000
            }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "f.bin", 150_000, &content[150_000..]),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer", &entry), DoneDecision::Committed);
        assert_eq!(std::fs::read(root.join("f.bin")).unwrap(), content);
    }

    #[test]
    fn read_chunk_sized_respects_bounds() {
        let root = tmp_root();
        let content: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        write_bytes(&root, "f.bin", &content);
        // A small cap reads at most that many bytes.
        let small = read_chunk_sized(&root, "f.bin", 0, 8192).unwrap();
        assert_eq!(small.len(), 8192);
        assert_eq!(small, content[..8192]);
        // Offset + small cap reads the tail.
        let tail = read_chunk_sized(&root, "f.bin", 190_000, 8192).unwrap();
        assert_eq!(tail, content[190_000..198_192]);
        // Over the protocol max is capped, never more than a chunk.
        let big = read_chunk_sized(&root, "f.bin", 0, 1_000_000).unwrap();
        assert_eq!(big.len(), FILE_CHUNK_BYTES);
        // Zero is clamped to 1 byte, never an empty read that would
        // look like end-of-file to the sender.
        let one = read_chunk_sized(&root, "f.bin", 0, 0).unwrap();
        assert_eq!(one.len(), 1);
        // Past EOF reads empty (the sender stops there).
        assert!(read_chunk_sized(&root, "f.bin", 200_000, 8192)
            .unwrap()
            .is_empty());
    }
}
