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
//! - A scan that cannot read a file or a directory never reports it
//!   as deleted (Round 2, #31): scan results distinguish
//!   confirmed-missing from temporarily-unreadable / skipped, the
//!   engine keeps the last valid manifest entry for anything
//!   uncertain, and only a confirmed absence becomes a tombstone.
//!   A FileDelete carries the hash of the version being deleted (the
//!   last content both sides agreed on), so the receiver can tell a
//!   live delete from a stale one.
//! - Remote deletes and overwrites are decided against the file as
//!   it is on disk right now, not the last scan (Round 2, #32): a
//!   file created or edited since the scan is never silently
//!   deleted or overwritten, a file deleted locally and recreated
//!   is not killed by a delete aimed at the old version, and the
//!   manifest is only updated after the disk operation succeeds.
//!   A remote delete that conflicts with a local edit still goes
//!   through the #4 conflict-file route — it never silently wins.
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
//! - Root confinement (Round 2, #34): every file operation goes
//!   through `join_under`, which resolves the path under a
//!   canonicalised root handle and refuses any component that is a
//!   symlink — a symlinked directory inside the folder can never
//!   redirect a read, write, delete or conflict-preserve outside
//!   it. The scanner never follows symlinks either (a symlink is
//!   skipped, its former children kept uncertain, #31). Names that
//!   would collide on the receiving end are detected, not merged:
//!   two files differing only by case or Unicode normalisation
//!   (macOS NFD vs Windows/Linux NFC), and Windows reserved device
//!   names (CON, PRN, AUX, NUL, COM1–9, LPT1–9), are skipped at
//!   scan time and refused at receive time — the existing file is
//!   kept and the conflict is logged, never silently overwritten.

use crate::protocol::{FileEntry, FILE_CHUNK_BYTES, FILE_TMP_DIR, MAX_FILE_BYTES};
use crate::{err, Result};
use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A local change the scanner found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalChange {
    /// New or modified file; send FileMeta + chunks to every peer.
    Upsert(FileEntry),
    /// File vanished locally; record the tombstone, send FileDelete.
    /// `target_hash` is the hash of the version being deleted (the
    /// last content both sides agreed on, Round 2 #32): the receiver
    /// only applies the delete while its disk copy still holds that
    /// version. None when the file was never agreed on.
    Delete {
        path: String,
        deleted_ms: u64,
        target_hash: Option<String>,
    },
}

/// What to do about one entry in a peer's manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAction {
    /// Our copy is missing or older: ask the peer for the file.
    Download(String),
    /// Our tombstone says we deleted this file after the peer's copy
    /// was written: tell the peer to delete its stale copy.
    /// `target_hash` is the version our tombstone targets (the last
    /// content both sides agreed on): the peer only applies the
    /// delete while it still holds that version (Round 2, #32).
    DeleteRemote {
        path: String,
        deleted_ms: u64,
        target_hash: Option<String>,
    },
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
    /// Hash or size mismatch; temp file discarded. This is a
    /// checksum failure only — a commit that fails for any other
    /// reason reports `CommitFailed`, so the status window can tell
    /// "the bytes were wrong" from "the disk refused the file"
    /// (Round 2, #42: every commit failure used to display as a
    /// hash problem).
    Mismatch,
    /// The bytes verified, but the commit to disk failed — the
    /// local file was unreadable, the conflict preserve failed,
    /// the name collided, or the rename / directory creation
    /// failed. `reason` says what, so the log (and the user) can
    /// act on it instead of re-downloading a file whose bytes were
    /// fine. The temp file is discarded; the next manifest exchange
    /// re-drives the transfer once the disk problem is fixed.
    CommitFailed { reason: String },
    /// The transfer is obsolete, not failed: the local copy moved
    /// on since agreement (or the peer still holds the agreed
    /// content while we moved on), so the received bytes are
    /// dropped. The next manifest exchange re-drives the file from
    /// the side that actually holds the newer version. Logged as a
    /// stale transfer, never as a hash or disk failure.
    Stale,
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
    /// The delete targets a version this path no longer holds: the
    /// file was deleted locally and recreated since, with different
    /// content (Round 2, #32). The delete is stale for the current
    /// incarnation — the file is kept, the manifest is untouched,
    /// and no conflict file is created. The peer learns the new
    /// version from our next manifest.
    Stale,
    /// The disk delete failed (file locked, permission denied) or
    /// the local file could not be read to verify it (Round 2,
    /// #32): the file is kept and the manifest is unchanged, so the
    /// delete is re-driven on the next manifest exchange instead of
    /// the manifest claiming a file is gone while it is still on
    /// disk. Never silently deletes a local edit we could not
    /// verify.
    DeleteFailed,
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

/// Why the scanner left a file out of the manifest (Round 2, #31).
/// Only a confirmed absence is a deletion — every other reason
/// leaves the file's last valid manifest entry in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// Over the size limit (MAX_FILE_BYTES): never synced, but a
    /// file that grows over the limit is NOT a deletion — the peer
    /// keeps its copy.
    Oversize,
    /// Symlink: never synced. A regular file replaced by a symlink
    /// is not a confirmed deletion either.
    Symlink,
    /// Present but could not be read (metadata or hash failed, e.g.
    /// locked by another app or permission denied): its absence
    /// from this scan proves nothing.
    Unreadable,
    /// A name that would collide on the receiving end (Round 2,
    /// #34): another file in the same directory differs only by
    /// case or Unicode normalisation, or the name is a Windows
    /// reserved device name. The first spelling wins; this one is
    /// never synced, and the existing file is kept.
    NameConflict,
    /// Inside a directory whose listing failed.
    DirUnavailable,
}

/// Files the scanner refuses to sync, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
    pub kind: SkipKind,
}

/// Result of scanning the sync folder (Round 2, #31). The manifest
/// only lists files the scan actually saw; `uncertain` paths and
/// `uncertain_prefixes` say whose absence is NOT evidence of a
/// deletion, so the engine keeps their last valid manifest entries
/// instead of tombstoning them. A genuinely deleted file or
/// directory is confirmed by the next scan — when its parent no
/// longer lists it, it is not uncertain then — and only then
/// tombstoned, one scan cycle later, never lost to a transient
/// read failure.
#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    /// Files the scan saw, with hashes.
    pub manifest: BTreeMap<String, FileEntry>,
    /// Files left out, with reasons (for the log).
    pub skipped: Vec<SkippedFile>,
    /// Exact paths whose absence from `manifest` proves nothing
    /// (oversize, unreadable, symlink).
    pub uncertain: std::collections::HashSet<String>,
    /// Directory prefixes (rel paths; "" is the whole tree) whose
    /// listing failed: every previously-known path under one is
    /// uncertain. The root itself lands here when the sync folder
    /// is gone (drive unmounted) — the whole manifest is kept.
    pub uncertain_prefixes: Vec<String>,
    /// True when any directory listing failed or the root could
    /// not be read.
    pub incomplete: bool,
}

impl ScanReport {
    /// True when `path`'s absence from the manifest is not evidence
    /// of a deletion.
    pub fn is_uncertain(&self, path: &str) -> bool {
        path_is_uncertain(&self.uncertain, &self.uncertain_prefixes, path)
    }
}

/// Shared by `ScanReport::is_uncertain` and `on_local_scan` (which
/// destructures the report, so it cannot call the method on it).
fn path_is_uncertain(
    uncertain: &std::collections::HashSet<String>,
    uncertain_prefixes: &[String],
    path: &str,
) -> bool {
    if uncertain.contains(path) {
        return true;
    }
    uncertain_prefixes
        .iter()
        .any(|p| p.is_empty() || path == p.as_str() || path.starts_with(&format!("{p}/")))
}

/// What a path holds on disk right now (Round 2, #32). `Absent`
/// and `Unreadable` are different facts and must never be confused:
/// an unreadable file may hold a newer edit, so it blocks deletes
/// and overwrites instead of looking like a deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DiskState {
    /// No file at this path.
    Absent,
    /// The file is there; the entry is freshly hashed when (size,
    /// mtime) moved since the scan, else the scanned entry.
    Present(FileEntry),
    /// A file is there but it cannot be read (metadata or hash
    /// failed): its content is unknown.
    Unreadable,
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

/// Normalised key for comparing two file names for conflicts:
/// NFC-normalised, then lowercased (Round 2, #34). macOS stores
/// names NFD while Windows/Linux use NFC, and the filesystems in
/// practice are case-insensitive, so two names differing only by
/// normalisation or case are the same file on the receiving end —
/// syncing both would silently overwrite one with the other.
pub fn name_conflict_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    name.nfc().collect::<String>().to_lowercase()
}

/// True when `rel_path` names a file Windows cannot create (Round 2,
/// #34): any component whose stem (up to the first `.`) is a reserved
/// device name — CON, PRN, AUX, NUL, COM1–COM9, LPT1–LPT9 — matched
/// case-insensitively. A macOS peer can hold such a file; it is
/// skipped at scan time and refused at receive time, never synced,
/// so a Windows peer never receives a file it cannot write.
pub fn is_windows_reserved_name(rel_path: &str) -> bool {
    rel_path.split('/').any(|component| {
        let stem = component.split('.').next().unwrap_or(component);
        let upper = stem.to_ascii_uppercase();
        matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.as_bytes()[3].is_ascii_digit()
                && upper.as_bytes()[3] != b'0')
    })
}

/// A file already on disk in `dest`'s directory whose name is the
/// same file under a different case or Unicode normalisation
/// (Round 2, #34). On a case-insensitive filesystem the rename in
/// `on_remote_done` would silently overwrite it; the commit is
/// refused and the existing file kept instead. Returns the
/// on-disk spelling, or None when no such file exists. An
/// identical spelling is not a conflict.
fn case_conflict_on_disk(dest: &Path) -> Option<String> {
    let parent = dest.parent()?;
    let name = dest.file_name()?.to_string_lossy();
    let key = name_conflict_key(&name);
    let entries = std::fs::read_dir(parent).ok()?;
    for e in entries.flatten() {
        let s = e.file_name().to_string_lossy().into_owned();
        if s != name && name_conflict_key(&s) == key {
            return Some(s);
        }
    }
    None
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
/// settled folder is cheap.
///
/// The scan never reports a file as gone unless it is confirmed
/// missing (Round 2, #31): a file or directory the scan could not
/// read is recorded in the report as uncertain, and the engine
/// keeps its last valid entry for it. Only a scan that fully
/// succeeded for a path may tombstone it.
pub fn scan_dir(root: &Path, prev: Option<&BTreeMap<String, FileEntry>>) -> Result<ScanReport> {
    scan_dir_with(root, prev, false)
}

/// Like `scan_dir`, but `force_rehash` re-hashes every file instead
/// of reusing the (size, mtime) cache (Round 2, #43). The cache
/// misses an edit that keeps the file's size and mtime — an editor
/// that preserves the timestamp, or a restore that re-stamps it —
/// so the periodic full reconciliation runs with `force_rehash` to
/// catch what the event-driven fast path never saw. Slower (every
/// byte is read), so it runs on a long cycle, not every tick.
pub fn scan_dir_with(
    root: &Path,
    prev: Option<&BTreeMap<String, FileEntry>>,
    force_rehash: bool,
) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    // Round 2, #34: work under the canonicalised root (see
    // `canonical_root`) so a symlinked sync folder cannot redirect
    // the scan outside it. The manifest's rel paths are unaffected.
    let root = canonical_root(root);
    // Names already seen in this scan, keyed by the normalised
    // conflict key (Round 2, #34): the first spelling of a
    // case/normalisation-colliding pair wins, the rest are skipped.
    let mut seen: HashMap<String, String> = HashMap::new();
    scan_rec(
        &root,
        Path::new(""),
        prev,
        &mut report,
        &mut seen,
        force_rehash,
    );
    Ok(report)
}

/// True when `path` is `prefix` itself or lives under it.
fn under_prefix(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// Drop every manifest entry at or under `prefix`, and the
/// name-conflict keys that pointed at them (Round 2, #34): a
/// removed file's key must not keep blocking a later file with the
/// same normalised name.
fn remove_prefix(report: &mut ScanReport, seen: &mut HashMap<String, String>, prefix: &str) {
    let removed: Vec<String> = report
        .manifest
        .keys()
        .filter(|p| under_prefix(p, prefix))
        .cloned()
        .collect();
    for p in removed {
        report.manifest.remove(&p);
        let key = name_conflict_key(&p);
        if seen.get(&key).is_some_and(|v| v == &p) {
            seen.remove(&key);
        }
    }
}

/// Incremental scan (Round 2, #43): re-scan only the `changed`
/// paths against the previous manifest, instead of walking the
/// whole tree. The report's manifest is the FULL manifest (previous
/// entries plus the deltas), so `on_local_scan` diffs it exactly
/// like a full scan's report — a changed file is an Upsert, a
/// confirmed-missing path is a Delete, and anything the incremental
/// pass could not confirm stays uncertain and keeps its last valid
/// entry (#31).
///
/// A path the filesystem watcher reported is re-hashed
/// unconditionally: the event is the evidence of change, so a
/// same-size edit that kept its mtime — invisible to the (size,
/// mtime) cache — is caught here. The periodic forced-rehash full
/// scan (`scan_dir_with(force_rehash = true)`) catches the same
/// edit when its event was lost, and the periodic plain full scan
/// re-converges everything else a lost event could hide.
pub fn scan_changed(
    root: &Path,
    prev: &BTreeMap<String, FileEntry>,
    changed: &[String],
) -> Result<ScanReport> {
    let root = canonical_root(root);
    let mut report = ScanReport {
        manifest: prev.clone(),
        ..Default::default()
    };
    // Name-conflict keys already in the manifest (Round 2, #34):
    // the first spelling wins, so a changed path that collides with
    // an existing entry is skipped, never synced over it.
    let mut seen: HashMap<String, String> = HashMap::new();
    for path in prev.keys() {
        seen.insert(name_conflict_key(path), path.clone());
    }
    // Sorted + deduped: a burst of events for one path (an editor
    // save is create + several modifies) scans it once. A directory
    // sorts before its children, so a subtree re-scan covers the
    // children too — `scanned_dirs` skips them below instead of
    // re-hashing each one.
    let mut paths: Vec<&str> = changed.iter().map(String::as_str).collect();
    paths.sort_unstable();
    paths.dedup();
    let mut scanned_dirs: Vec<&str> = Vec::new();
    for rel_str in paths {
        if !validate_rel_path(rel_str) || is_ignored(rel_str) {
            continue;
        }
        if scanned_dirs.iter().any(|d| under_prefix(rel_str, d)) {
            continue;
        }
        if scan_changed_path(&root, rel_str, prev, &mut report, &mut seen) {
            scanned_dirs.push(rel_str);
        }
    }
    Ok(report)
}

/// Re-scan one changed path. Returns true when the path was a
/// directory whose subtree was re-scanned (so the caller can skip
/// its children).
fn scan_changed_path(
    root: &Path,
    rel_str: &str,
    prev: &BTreeMap<String, FileEntry>,
    report: &mut ScanReport,
    seen: &mut HashMap<String, String>,
) -> bool {
    let full = root.join(rel_str.replace('/', std::path::MAIN_SEPARATOR_STR));
    match std::fs::symlink_metadata(&full) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Gone. Confirmed only when the parent listing succeeds
            // without it; otherwise uncertain (#31).
            confirm_missing(root, rel_str, prev, report, seen);
            false
        }
        Err(_) => {
            // The entry is there but its type cannot be told:
            // unconfirmed, not deleted.
            report.uncertain.insert(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: "unreadable".to_string(),
                kind: SkipKind::Unreadable,
            });
            report.incomplete = true;
            false
        }
        Ok(m) if m.file_type().is_symlink() => {
            // A symlink is never synced — but a file replaced by one
            // is not a confirmed deletion (#31): the path and
            // everything that used to live under it stay uncertain.
            report.uncertain.insert(rel_str.to_string());
            report.uncertain_prefixes.push(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: "symlink".to_string(),
                kind: SkipKind::Symlink,
            });
            false
        }
        Ok(m) if m.is_dir() => {
            // Re-scan the subtree with the full-scan logic (same
            // rules, same uncertain marking); the merge replaces
            // everything under this prefix, so a file deleted from
            // the directory vanishes from the manifest while an
            // unreadable one stays uncertain.
            let mut sub = ScanReport::default();
            scan_rec(root, Path::new(rel_str), Some(prev), &mut sub, seen, false);
            remove_prefix(report, seen, rel_str);
            report.manifest.extend(sub.manifest);
            report.skipped.extend(sub.skipped);
            report.uncertain.extend(sub.uncertain);
            report.uncertain_prefixes.extend(sub.uncertain_prefixes);
            report.incomplete |= sub.incomplete;
            true
        }
        Ok(m) if m.is_file() => {
            scan_changed_file(root, rel_str, report, seen);
            false
        }
        Ok(_) => {
            // A socket, fifo or device where a file was: the file
            // itself is unconfirmed, not deleted.
            report.uncertain.insert(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: "not a regular file".to_string(),
                kind: SkipKind::Unreadable,
            });
            false
        }
    }
}

/// Confirm a vanished path against its parent directory's listing:
/// the parent is the witness. A listing that succeeds without the
/// name confirms the deletion (and, when the path was a directory,
/// everything under it). A listing that fails proves nothing (#31).
fn confirm_missing(
    root: &Path,
    rel_str: &str,
    prev: &BTreeMap<String, FileEntry>,
    report: &mut ScanReport,
    seen: &mut HashMap<String, String>,
) {
    let (parent_rel, name) = match rel_str.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", rel_str),
    };
    let parent_full = if parent_rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(parent_rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    match std::fs::read_dir(&parent_full) {
        Ok(entries) => {
            let still_there = entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy() == name);
            if still_there {
                // Raced with a recreate between the event and this
                // check: re-scan it as present instead of deleting
                // a live file. (The re-scan sees the file, so it
                // takes the present branch — no loop.)
                scan_changed_path(root, rel_str, prev, report, seen);
            } else {
                remove_prefix(report, seen, rel_str);
            }
        }
        Err(_) => {
            // Parent unreadable: unconfirmed, not deleted (#31).
            if prev
                .keys()
                .any(|p| under_prefix(p, rel_str) && p != rel_str)
            {
                report.uncertain_prefixes.push(rel_str.to_string());
            } else {
                report.uncertain.insert(rel_str.to_string());
            }
            report.incomplete = true;
        }
    }
}

/// Re-scan one changed file: re-hash unconditionally (Round 2,
/// #43 — the event is the evidence of change, so a same-size edit
/// that kept its mtime is caught here, where the (size, mtime)
/// cache would miss it). Mirrors the file branch of `scan_rec`,
/// minus the DirEntry fast path.
fn scan_changed_file(
    root: &Path,
    rel_str: &str,
    report: &mut ScanReport,
    seen: &mut HashMap<String, String>,
) {
    // Round 2, #34: a Windows reserved device name can never be
    // created on the receiving end — skip it (uncertain, so a file
    // renamed to one is not tombstoned on the peer).
    if is_windows_reserved_name(rel_str) {
        report.uncertain.insert(rel_str.to_string());
        report.skipped.push(SkippedFile {
            path: rel_str.to_string(),
            reason: "Windows reserved file name".to_string(),
            kind: SkipKind::NameConflict,
        });
        return;
    }
    // Round 2, #34: two files differing only by case or Unicode
    // normalisation are one file on the receiving end. The first
    // spelling seen wins — which is the existing manifest entry
    // when the changed path collides with one.
    let conflict_key = name_conflict_key(rel_str);
    if let Some(first) = seen.get(&conflict_key) {
        if first != rel_str {
            report.uncertain.insert(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: format!("name conflicts with {first} (case or Unicode normalisation)"),
                kind: SkipKind::NameConflict,
            });
            return;
        }
    }
    seen.insert(conflict_key, rel_str.to_string());
    let full = root.join(rel_str.replace('/', std::path::MAIN_SEPARATOR_STR));
    let meta = match std::fs::metadata(&full) {
        Ok(m) => m,
        Err(_) => {
            // Was in the manifest, now unreadable (locked,
            // permission denied): keep the last valid entry.
            report.uncertain.insert(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: "unreadable".to_string(),
                kind: SkipKind::Unreadable,
            });
            report.incomplete = true;
            return;
        }
    };
    if !meta.is_file() {
        // Became a directory (or something else) between the
        // dispatcher's check and now: unconfirmed, not deleted.
        report.uncertain.insert(rel_str.to_string());
        report.incomplete = true;
        return;
    }
    let size = meta.len();
    if size > MAX_FILE_BYTES {
        // Over the limit: never synced — but not a deletion, so
        // the peer keeps its copy and the last valid entry stays.
        report.uncertain.insert(rel_str.to_string());
        report.skipped.push(SkippedFile {
            path: rel_str.to_string(),
            reason: format!("larger than {} MiB", MAX_FILE_BYTES / (1024 * 1024)),
            kind: SkipKind::Oversize,
        });
        return;
    }
    let mtime = mtime_ms(&meta);
    match hash_file(&full) {
        Ok(hash) => {
            report.manifest.insert(
                rel_str.to_string(),
                FileEntry {
                    path: rel_str.to_string(),
                    size,
                    hash,
                    mtime_ms: mtime,
                },
            );
        }
        Err(_) => {
            // Hashing failed (locked mid-read, permission denied):
            // unconfirmed, not deleted.
            report.uncertain.insert(rel_str.to_string());
            report.skipped.push(SkippedFile {
                path: rel_str.to_string(),
                reason: "unreadable".to_string(),
                kind: SkipKind::Unreadable,
            });
            report.incomplete = true;
        }
    }
}

/// Canonicalise the sync root (Round 2, #34): the engine's trusted
/// root handle. A root reached through a symlink (e.g. a symlinked
/// folder the user picked) is resolved once, so every `join_under`
/// below it starts from a real directory. Falls back to the path as
/// given when it cannot be canonicalised yet (a folder that does
/// not exist until the first scan creates it) — the join checks
/// still apply to whatever it resolves to.
fn canonical_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn scan_rec(
    root: &Path,
    rel: &Path,
    prev: Option<&BTreeMap<String, FileEntry>>,
    report: &mut ScanReport,
    seen: &mut HashMap<String, String>,
    force_rehash: bool,
) {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let prefix = rel.to_string_lossy().replace('\\', "/");
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => {
            // The directory vanished between the parent listing and
            // this read (NotFound), is permission-denied, or sits on
            // a drive that is not ready: its contents are
            // unconfirmed, not deleted. Mark the whole subtree
            // uncertain and carry on with the siblings — one bad
            // directory must not abort (and thereby freeze) the
            // scan of everything else. The root itself lands here
            // with prefix "" when the sync folder is gone, so the
            // whole manifest is kept until the drive comes back.
            if !rel.as_os_str().is_empty() {
                report.skipped.push(SkippedFile {
                    path: prefix.clone(),
                    reason: "directory unreadable".to_string(),
                    kind: SkipKind::DirUnavailable,
                });
            }
            report.uncertain_prefixes.push(prefix);
            report.incomplete = true;
            return;
        }
    };
    for item in entries {
        let item = match item {
            Ok(i) => i,
            Err(_) => {
                // One entry could not be read; its name is unknown,
                // so nothing precise can be marked — record only
                // that this scan is incomplete.
                report.incomplete = true;
                continue;
            }
        };
        let ft = match item.file_type() {
            Ok(t) => t,
            Err(_) => {
                // The entry is there but its type cannot be told:
                // unconfirmed, not deleted.
                let p = rel_path_of(root, &item.path());
                report.uncertain.insert(p.clone());
                report.skipped.push(SkippedFile {
                    path: p,
                    reason: "unreadable".to_string(),
                    kind: SkipKind::Unreadable,
                });
                report.incomplete = true;
                continue;
            }
        };
        if ft.is_symlink() {
            let p = rel_path_of(root, &item.path());
            // A symlink is never synced — but a directory replaced
            // by a symlink must not orphan its former children: the
            // path acts as a prefix, so everything that used to live
            // under it stays uncertain (not deleted) until a later
            // scan confirms it is really gone.
            report.uncertain.insert(p.clone());
            report.uncertain_prefixes.push(p.clone());
            report.skipped.push(SkippedFile {
                path: p,
                reason: "symlink".to_string(),
                kind: SkipKind::Symlink,
            });
            continue;
        }
        let child_rel = rel.join(item.file_name());
        let rel_str = child_rel.to_string_lossy().replace('\\', "/");
        if ft.is_dir() {
            if is_ignored(&rel_str) {
                // Note: an ignored directory is never descended into,
                // so its children can never be in the manifest — a
                // directory *renamed to* an ignored name looks like a
                // plain rename (delete + create with an invisible
                // create side), the same as any other rename in this
                // engine. No uncertain marking is possible here: the
                // old paths are gone from the listing entirely.
                continue;
            }
            scan_rec(root, &child_rel, prev, report, seen, force_rehash);
            continue;
        }
        if !ft.is_file() {
            // A socket, fifo or device where a file was: the file
            // itself is unconfirmed, not deleted.
            report.uncertain.insert(rel_str.clone());
            report.skipped.push(SkippedFile {
                path: rel_str,
                reason: "not a regular file".to_string(),
                kind: SkipKind::Unreadable,
            });
            continue;
        }
        if is_ignored(&rel_str) {
            continue;
        }
        // Round 2, #34: a Windows reserved device name can never be
        // created on the receiving end — skip it (uncertain, so a
        // file renamed to one is not tombstoned on the peer) and log
        // it with the other skipped files.
        if is_windows_reserved_name(&rel_str) {
            report.uncertain.insert(rel_str.clone());
            report.skipped.push(SkippedFile {
                path: rel_str.clone(),
                reason: "Windows reserved file name".to_string(),
                kind: SkipKind::NameConflict,
            });
            continue;
        }
        // Round 2, #34: two files differing only by case or Unicode
        // normalisation are one file on the receiving end — syncing
        // both would silently overwrite one with the other. The
        // first spelling seen wins; this one is skipped (uncertain,
        // so it is not tombstoned either). Which spelling wins
        // follows read_dir order; the skipped path is logged, so the
        // user can rename it and sync it properly.
        let conflict_key = name_conflict_key(&rel_str);
        if let Some(first) = seen.get(&conflict_key) {
            // A different path already holds this normalised name:
            // the first spelling wins. The same path re-scanned
            // (an incremental subtree pass seeds `seen` from the
            // previous manifest, Round 2 #43) is not a conflict.
            if first != &rel_str {
                report.uncertain.insert(rel_str.clone());
                report.skipped.push(SkippedFile {
                    path: rel_str.clone(),
                    reason: format!("name conflicts with {first} (case or Unicode normalisation)"),
                    kind: SkipKind::NameConflict,
                });
                continue;
            }
        }
        seen.insert(conflict_key, rel_str.clone());
        let meta = match item.metadata() {
            Ok(m) => m,
            Err(_) => {
                // Was in the manifest, now unreadable (locked,
                // permission denied): keep the last valid entry.
                report.uncertain.insert(rel_str.clone());
                report.skipped.push(SkippedFile {
                    path: rel_str,
                    reason: "unreadable".to_string(),
                    kind: SkipKind::Unreadable,
                });
                report.incomplete = true;
                continue;
            }
        };
        let size = meta.len();
        if size > MAX_FILE_BYTES {
            // Over the limit: never synced — but a file that grows
            // over the limit is not a deletion, so the peer keeps
            // its copy and the last valid entry stays.
            report.uncertain.insert(rel_str.clone());
            report.skipped.push(SkippedFile {
                path: rel_str,
                reason: format!("larger than {} MiB", MAX_FILE_BYTES / (1024 * 1024)),
                kind: SkipKind::Oversize,
            });
            continue;
        }
        let mtime = mtime_ms(&meta);
        // Round 2, #43: `force_rehash` skips the (size, mtime)
        // cache entirely — a same-size edit that kept its mtime is
        // invisible to the cache, so the periodic reconciliation
        // re-hashes everything to catch it.
        let hash = match prev.and_then(|p| p.get(&rel_str)) {
            Some(old) if !force_rehash && old.size == size && old.mtime_ms == mtime => {
                old.hash.clone()
            }
            _ => match hash_file(&item.path()) {
                Ok(h) => h,
                Err(_) => {
                    // Hashing failed (locked mid-read, permission
                    // denied): unconfirmed, not deleted.
                    report.uncertain.insert(rel_str.clone());
                    report.skipped.push(SkippedFile {
                        path: rel_str,
                        reason: "unreadable".to_string(),
                        kind: SkipKind::Unreadable,
                    });
                    report.incomplete = true;
                    continue;
                }
            },
        };
        report.manifest.insert(
            rel_str.clone(),
            FileEntry {
                path: rel_str,
                size,
                hash,
                mtime_ms: mtime,
            },
        );
    }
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
///
/// Round 2, #34: no component below the root may be a symlink — a
/// symlinked directory inside the folder would otherwise redirect
/// the read, write, delete or conflict-preserve that follows this
/// join outside the root. Only components that exist are checked
/// (a commit destination may not exist yet); the root itself is
/// canonicalised at engine construction, so it is never checked
/// here — on macOS the temp dir itself sits under a symlinked
/// `/var`, and the root spelling is the canonical one. A symlink
/// swapped in between this check and the I/O (TOCTOU) is accepted:
/// a local writer with that access could already do worse.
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
    let mut probe = root.to_path_buf();
    let mut parts = rel_path.split('/').peekable();
    while let Some(part) = parts.next() {
        probe.push(part);
        match std::fs::symlink_metadata(&probe) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(err(format!("refusing path through symlink: {rel_path}")));
            }
            // Windows reports a child of a regular file as NotFound.
            // Do not mistake this obstruction for a confirmed deletion.
            Ok(m) if parts.peek().is_some() && !m.is_dir() => {
                return Err(err(format!("non-directory parent: {rel_path}")));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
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
    #[cfg(windows)]
    let f = {
        use std::os::windows::fs::OpenOptionsExt;
        // File::open only requests read access. SetFileTime requires
        // FILE_WRITE_ATTRIBUTES, even for files we just received.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path)?
    };
    #[cfg(not(windows))]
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
    /// Paths deleted locally and then recreated (Round 2, #32): the
    /// current incarnation postdates a local deletion, so a remote
    /// delete aimed at the old version is stale for it. Set in
    /// `on_local_scan` when a file reappears after a tombstone,
    /// cleared when a peer's manifest lists the recreated version
    /// (the peer has learned it) or the path leaves the manifest.
    /// In-memory only: after a restart the marker is gone and a
    /// re-sent stale delete takes the #4 conflict route instead —
    /// content is still preserved, just as a conflict file.
    recreated: std::collections::HashSet<String>,
    /// File conflicts recorded since start (both directions).
    pub conflicts: u64,
    /// The most recent conflict, for the status window.
    pub latest_conflict: Option<ConflictRecord>,
    /// Partially received paged manifests, per peer id (Round 2,
    /// #36): pages are accumulated here until the last one arrives,
    /// and only the complete manifest is processed — a single page
    /// must never be treated as the peer's whole manifest.
    manifest_pages: HashMap<String, ManifestPages>,
}

/// Version of the persisted file-sync baseline (Round 2, #38). A
/// file with any other version is ignored on load — never trusted
/// on a guess.
pub const FILESYNC_STATE_VERSION: u32 = 1;

/// One in-progress incoming transfer, as persisted in the resume
/// index (Round 2, #38): enough to re-create the `IncomingFile`
/// after a restart. `tmp_name` is the file name under
/// `.macwinsync-tmp/` (the deterministic `{peer}-{hash}.part`
/// name); the bytes on disk are the checkpoint — `received` is
/// clamped to the tmp file's actual length on restore, like
/// `on_remote_meta` does, so a stale counter can never claim bytes
/// that are not there. `mtime_ms` is deliberately not stored: the
/// FileMeta that re-drives the transfer carries the sender's mtime,
/// and the commit stamps from the FileDone envelope, never from
/// this entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResumeEntry {
    pub peer_id: String,
    pub path: String,
    pub hash: String,
    pub size: u64,
    pub received: u64,
    pub tmp_name: String,
}

/// The persisted per-directory file-sync baseline (Round 2, #38):
/// delete confirmations, agreement history, and the resume index,
/// all for one sync folder. Stored in `filesync-state.json`, keyed
/// by the canonical root path string, so each folder keeps its own
/// baseline and a root switch can never apply the old folder's
/// tombstones to the new one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSyncState {
    pub version: u32,
    pub root: String,
    pub tombstones: HashMap<String, u64>,
    pub agreed: HashMap<String, Vec<FileEntry>>,
    pub resume: Vec<ResumeEntry>,
}

/// What `restore` recovered from a persisted baseline (Round 2,
/// #38). `tmp_names` is the set of temp file names the restored
/// resume index still needs — the startup cleanup must not delete
/// those `.part` files as orphans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub tombstones: usize,
    pub agreed: usize,
    pub resumed: usize,
    pub skipped: usize,
    pub tmp_names: HashSet<String>,
}

/// A SHA-256 hex digest: 64 hex chars. File hashes are always
/// produced by `hash_file`, so anything else in a persisted
/// baseline is corruption, not a version worth restoring.
fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A plain file name: no separators, no parent references. A resume
/// entry's tmp name must be one, so a crafted baseline can never
/// make `restore` open a path outside the tmp dir.
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != "." && name != ".."
}

/// Accumulation state for one peer's paged manifest (Round 2, #36).
#[derive(Debug, Default)]
struct ManifestPages {
    /// Total page count the sender announced.
    total: u32,
    /// Next page index expected (pages arrive in order on one
    /// connection).
    next: u32,
    /// Entries collected so far, in page order.
    files: Vec<FileEntry>,
}

impl FileEngine {
    pub fn new(root: PathBuf) -> Self {
        Self {
            // Round 2, #34: the trusted root handle — canonicalised
            // once, so a symlinked sync folder cannot redirect any
            // operation below it.
            root: canonical_root(&root),
            local: BTreeMap::new(),
            remote: HashMap::new(),
            tombstones: HashMap::new(),
            incoming: HashMap::new(),
            files_synced: 0,
            device_name: String::new(),
            agreed: HashMap::new(),
            recreated: std::collections::HashSet::new(),
            conflicts: 0,
            latest_conflict: None,
            manifest_pages: HashMap::new(),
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
    /// setting). Local/remote manifests, in-progress transfers,
    /// agreement history, and tombstones are dropped — the next scan
    /// rebuilds the manifest from scratch and the next manifest
    /// exchange re-syncs. Tombstones belong to the old folder: a file
    /// deleted there must not be deleted in the new one (Round 2,
    /// #38 — the caller snapshots the old root's baseline to disk
    /// before this call, and restores it if the user switches back).
    /// Agreement history is dropped with the manifests: it describes
    /// the old folder's contents, and the next exchange
    /// re-establishes it (a path both sides created independently in
    /// the new folder is then correctly treated as a divergence).
    pub fn set_root(&mut self, root: PathBuf) {
        self.root = canonical_root(&root);
        self.local.clear();
        self.remote.clear();
        self.incoming.clear();
        self.agreed.clear();
        self.recreated.clear();
        // Round 2, #38: the old folder's tombstones die with the
        // switch — they were snapshotted to disk by the caller.
        self.tombstones.clear();
        // A half-received paged manifest belongs to the old folder
        // too (Round 2, #36): its entries must never complete
        // against the new folder's manifest.
        self.manifest_pages.clear();
    }

    /// Snapshot the current baseline for persistence (Round 2, #38):
    /// tombstones, agreement history, and the resume index, all for
    /// this root. The caller writes it under the canonical root key.
    pub fn snapshot(&self) -> FileSyncState {
        FileSyncState {
            version: FILESYNC_STATE_VERSION,
            root: self.root.to_string_lossy().into_owned(),
            tombstones: self.tombstones.clone(),
            agreed: self.agreed.clone(),
            resume: self.resume_entries(),
        }
    }

    /// The current in-progress incoming transfers as a resume index
    /// (Round 2, #38). Used by `snapshot` and by the scanner, which
    /// persists the baseline when this changes.
    pub fn resume_entries(&self) -> Vec<ResumeEntry> {
        let mut out = Vec::with_capacity(self.incoming.len());
        for ((peer_id, _), inc) in &self.incoming {
            let Some(tmp_name) = inc
                .tmp_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
            else {
                continue;
            };
            out.push(ResumeEntry {
                peer_id: peer_id.clone(),
                path: inc.entry.path.clone(),
                hash: inc.entry.hash.clone(),
                size: inc.entry.size,
                received: inc.received,
                tmp_name,
            });
        }
        // Deterministic order: the same engine state always snapshots
        // the same bytes, so the scanner's change check never fires
        // on HashMap iteration noise.
        out.sort_by(|a, b| a.peer_id.cmp(&b.peer_id).then_with(|| a.path.cmp(&b.path)));
        out
    }

    /// Restore a persisted baseline for THIS root (Round 2, #38).
    /// Returns None — restoring nothing — when the version is
    /// unknown or the state belongs to a different root: a baseline
    /// from another folder must never apply here. Otherwise replaces
    /// the tombstones, agreement history, and incoming transfers with
    /// the saved ones. A resume entry is re-created only when its
    /// temp file still exists under this root's tmp dir; `received`
    /// is clamped to the file's actual length on disk (and the file
    /// truncated back to it when longer), exactly like
    /// `on_remote_meta` — a stale counter can never claim bytes that
    /// are not there, and a missing temp file means the transfer
    /// restarts from 0 on the next manifest cycle. Entries that fail
    /// validation (bad path, bad hash, oversize, a temp name that is
    /// not a plain file name) are skipped and counted.
    pub fn restore(&mut self, state: FileSyncState) -> Option<RestoreReport> {
        if state.version != FILESYNC_STATE_VERSION {
            return None;
        }
        if state.root != self.root.to_string_lossy() {
            return None;
        }
        let mut report = RestoreReport::default();
        self.tombstones = state
            .tombstones
            .into_iter()
            .filter(|(p, _)| validate_rel_path(p))
            .collect();
        report.tombstones = self.tombstones.len();
        let mut agreed: HashMap<String, Vec<FileEntry>> = HashMap::new();
        for (path, mut history) in state.agreed {
            if !validate_rel_path(&path) {
                continue;
            }
            history.retain(|e| e.path == path && is_valid_hash(&e.hash));
            if history.is_empty() {
                continue;
            }
            // Keep the newest AGREED_HISTORY entries (newest last).
            if history.len() > AGREED_HISTORY {
                history.drain(..history.len() - AGREED_HISTORY);
            }
            agreed.insert(path, history);
        }
        report.agreed = agreed.len();
        self.agreed = agreed;
        self.incoming.clear();
        for r in state.resume {
            if !validate_rel_path(&r.path)
                || !is_valid_hash(&r.hash)
                || r.size > MAX_FILE_BYTES
                || !is_plain_file_name(&r.tmp_name)
            {
                report.skipped += 1;
                continue;
            }
            let tmp_path = self.root.join(FILE_TMP_DIR).join(&r.tmp_name);
            let Ok(actual) = std::fs::metadata(&tmp_path).map(|m| m.len()) else {
                // Temp file gone: the transfer restarts from 0.
                report.skipped += 1;
                continue;
            };
            let received = r.received.min(actual).min(r.size);
            if actual > received {
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&tmp_path) {
                    let _ = f.set_len(received);
                }
            }
            self.incoming.insert(
                (r.peer_id.clone(), r.path.clone()),
                IncomingFile {
                    entry: FileEntry {
                        path: r.path.clone(),
                        size: r.size,
                        hash: r.hash.clone(),
                        mtime_ms: 0,
                    },
                    received,
                    tmp_path,
                },
            );
            report.tmp_names.insert(r.tmp_name);
            report.resumed += 1;
        }
        Some(report)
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

    /// The file's state on disk right now, re-read instead of
    /// trusting the last scan (Round 2, #32): a file created or
    /// edited since the scanner last ran is invisible to the
    /// manifest, and a file that cannot be read must fail closed
    /// instead of being treated as absent — its content is unknown,
    /// so no delete or overwrite may be decided on its behalf.
    fn disk_state(&self, path: &str) -> DiskState {
        if !validate_rel_path(path) {
            return DiskState::Absent;
        }
        // Round 2, #34: a symlink where the file was, or anywhere
        // above it, is present-but-unreadable, never absent — Absent
        // would let a remote delete drop the manifest entry for a
        // path that is still there as a link, or let a manifest
        // treat linked content as a fresh download. The target may
        // live anywhere, so its content is unverifiable from inside
        // the root. (`symlink_metadata` only reports the final
        // component, so a linked parent is caught by the `join_under`
        // failure below instead.)
        let direct = self
            .root
            .join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        if std::fs::symlink_metadata(&direct).is_ok_and(|m| m.file_type().is_symlink()) {
            return DiskState::Unreadable;
        }
        let full = match join_under(&self.root, path) {
            Ok(p) => p,
            Err(_) => return DiskState::Unreadable,
        };
        let meta = match std::fs::metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DiskState::Absent,
            // Permission denied, a path component that is a file
            // (ENOTDIR), a locked file: present but unreadable.
            Err(_) => return DiskState::Unreadable,
        };
        if !meta.is_file() {
            // A directory (or something else) sits where the file
            // was: the file itself is gone.
            return DiskState::Absent;
        }
        if let Some(scanned) = self.local.get(path) {
            if meta.len() == scanned.size && mtime_ms(&meta) == scanned.mtime_ms {
                return DiskState::Present(scanned.clone());
            }
        }
        match hash_file(&full) {
            Ok(hash) => DiskState::Present(FileEntry {
                path: path.to_string(),
                size: meta.len(),
                hash,
                mtime_ms: mtime_ms(&meta),
            }),
            Err(_) => DiskState::Unreadable,
        }
    }

    /// The hash a FileDelete for `path` should target: the last
    /// content both sides agreed on (Round 2, #32). The receiver
    /// applies the delete only while its disk copy still holds that
    /// version; a different hash means the peer's copy is an edit
    /// or a recreation, not the deleted version. None when the path
    /// was never agreed on — the sender then omits the target and
    /// the receiver falls back to the pre-#32 agreement rule.
    pub fn delete_target_hash(&self, path: &str) -> Option<String> {
        self.agreed
            .get(path)
            .and_then(|h| h.last())
            .map(|e| e.hash.clone())
    }

    /// Every tombstone as (path, deleted_ms, target hash), for the
    /// manifest resend: a FileDelete re-sent from a tombstone
    /// carries the same target as the original (Round 2, #32).
    pub fn tombstone_deletes(&self) -> Vec<(String, u64, Option<String>)> {
        self.tombstones
            .iter()
            .map(|(p, ms)| (p.clone(), *ms, self.delete_target_hash(p)))
            .collect()
    }

    /// First free conflict path for `rel_path`: the base name, then
    /// ` (2)`, ` (3)`, … when a conflict file from the same second
    /// already exists, so a repeated conflict never overwrites an
    /// earlier one. "Exists" is case/normalisation-aware (Round 2,
    /// #34): on a case-insensitive filesystem a conflict file whose
    /// name differs only by case would overwrite the earlier one.
    fn unique_conflict_path(&self, rel_path: &str, now_ms: u64) -> Result<String> {
        let base = conflict_file_name(rel_path, &self.device_name, now_ms, None);
        if !self.conflict_name_taken(&base) {
            return Ok(base);
        }
        for n in 2..=1000u32 {
            let candidate = conflict_file_name(rel_path, &self.device_name, now_ms, Some(n));
            if !self.conflict_name_taken(&candidate) {
                return Ok(candidate);
            }
        }
        Err(err(format!(
            "too many conflict files for {rel_path} at the same second"
        )))
    }

    /// True when a conflict file at `rel_path` would clobber an
    /// existing file: the exact path exists, or a file in the same
    /// directory differs only by case or Unicode normalisation.
    fn conflict_name_taken(&self, rel_path: &str) -> bool {
        let full = self.root.join(rel_path);
        if full.exists() {
            return true;
        }
        case_conflict_on_disk(&full).is_some()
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
    /// absent, is kept. A pruned path is also marked recreated
    /// (Round 2, #32): the current incarnation postdates our
    /// deletion, so a remote delete aimed at the old version is
    /// stale for it — the peer supplies the target hash, so the
    /// marker works even though the agreement history itself does
    /// not survive a restart.
    pub fn prune_stale_tombstones(&mut self) -> usize {
        let before = self.tombstones.len();
        let mut pruned = Vec::new();
        self.tombstones.retain(|path, _| {
            // Round 2, #34: resolve through `join_under`, not a bare
            // `root.join` — a symlinked path is kept tombstoned
            // (its target is outside the root, so "the file is back"
            // cannot be verified from inside it).
            let keep = !validate_rel_path(path)
                || !join_under(&self.root, path).is_ok_and(|p| p.is_file());
            if !keep {
                pruned.push(path.clone());
            }
            keep
        });
        for path in pruned {
            self.recreated.insert(path);
        }
        before - self.tombstones.len()
    }

    /// Feed a fresh scan. Returns local changes: new/modified files
    /// to push, and vanished files to tombstone + delete remotely.
    /// A vanished file that reappears clears its tombstone — and
    /// marks the path recreated (Round 2, #32), so a remote delete
    /// aimed at the old version is stale for the new incarnation.
    /// A file the scan could not confirm (Round 2, #31: unreadable,
    /// oversize, in an unreadable directory) is NOT a deletion: its
    /// last valid manifest entry is kept and no tombstone is
    /// recorded, so the peer keeps its copy until a later scan
    /// confirms the file is really gone.
    pub fn on_local_scan(&mut self, report: ScanReport, now_ms: u64) -> Vec<LocalChange> {
        let ScanReport {
            manifest,
            uncertain,
            uncertain_prefixes,
            ..
        } = report;
        let mut changes = Vec::new();
        for (path, entry) in &manifest {
            if self.local.get(path) != Some(entry) {
                if self.tombstones.remove(path).is_some() {
                    self.recreated.insert(path.clone());
                }
                changes.push(LocalChange::Upsert(entry.clone()));
            }
        }
        for path in self.local.keys() {
            if !manifest.contains_key(path)
                && !path_is_uncertain(&uncertain, &uncertain_prefixes, path)
            {
                self.tombstones.insert(path.clone(), now_ms);
                self.recreated.remove(path);
                changes.push(LocalChange::Delete {
                    path: path.clone(),
                    deleted_ms: now_ms,
                    target_hash: self.delete_target_hash(path),
                });
            }
        }
        // Keep the last valid entry for anything the scan could not
        // confirm: absence from this manifest proves nothing about
        // it, so it stays synced as before instead of being
        // tombstoned on a transient read failure.
        let mut new_local = manifest;
        for (path, entry) in &self.local {
            if !new_local.contains_key(path)
                && path_is_uncertain(&uncertain, &uncertain_prefixes, path)
            {
                new_local.insert(path.clone(), entry.clone());
            }
        }
        self.local = new_local;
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
    /// agreed on downloads nothing. A file with no scanned entry is
    /// checked against the disk first (Round 2, #32): a just-created
    /// local file is never silently overwritten, and a tombstone
    /// only deletes the peer's copy while it still holds the
    /// deleted version — a recreated or edited copy is downloaded
    /// instead.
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
                    // No scanned entry — but the file may still be
                    // on disk, created since the last scan (Round 2,
                    // #32): check the disk before deciding anything,
                    // and never act on a stale tombstone for a file
                    // that is back on disk.
                    match self.disk_state(path) {
                        DiskState::Present(disk) => {
                            if disk.hash == entry.hash {
                                // We already hold the peer's content
                                // (unscanned): record the agreement
                                // and download nothing.
                                self.record_agreed(&disk);
                            } else {
                                // Different content, no agreement: a
                                // divergence — download it; the
                                // commit preserves our version as a
                                // conflict file (Phase 2, #4).
                                actions.push(RemoteAction::Download(path.clone()));
                            }
                        }
                        DiskState::Unreadable => {
                            // Cannot verify what is on disk: do
                            // nothing this round. The next scan
                            // reports the file uncertain and the
                            // manifest exchange retries later.
                        }
                        DiskState::Absent => {
                            // Genuinely absent: the tombstone
                            // decides — by content, not by clock
                            // (Round 2, #32). When our tombstone's
                            // target is the version the peer still
                            // holds, the peer's copy is the deleted
                            // one: tell it to delete. When the peer
                            // holds different content, it edited or
                            // recreated the file after our delete:
                            // download it instead of deleting a live
                            // version. A tombstone with no target
                            // (never agreed on) falls back to the
                            // old mtime rule.
                            match self.tombstones.get(path) {
                                Some(&deleted_ms) => {
                                    let target = self.delete_target_hash(path);
                                    let peer_holds_deleted = match &target {
                                        Some(t) => t == &entry.hash,
                                        None => deleted_ms > entry.mtime_ms,
                                    };
                                    if peer_holds_deleted {
                                        actions.push(RemoteAction::DeleteRemote {
                                            path: path.clone(),
                                            deleted_ms,
                                            target_hash: target,
                                        });
                                    } else {
                                        actions.push(RemoteAction::Download(path.clone()));
                                    }
                                }
                                None => actions.push(RemoteAction::Download(path.clone())),
                            }
                        }
                    }
                }
                Some(local) => match classify(&self.agreed, &local, entry) {
                    VersionRelation::Same => {
                        self.record_agreed(&local);
                        // The peer lists the version we hold: if
                        // this path was recreated locally, the peer
                        // has now learned the new incarnation, so a
                        // stale delete for the old one no longer
                        // needs ignoring (Round 2, #32).
                        self.recreated.remove(path);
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

    /// Feed one page of a peer's manifest (Round 2, #36). Returns
    /// `Some(actions)` once the manifest is complete — a single
    /// page, or the last page of a multi-page manifest — and `None`
    /// while more pages are still expected, so a partial manifest is
    /// never processed as if it were whole. Pages arrive in order on
    /// one connection; a page that arrives out of order (a stale
    /// page from before a reconnect, or a page past the announced
    /// total) drops the accumulation, and the next page 0 restarts
    /// it — the sender re-sends the whole manifest every 60 s, so a
    /// dropped accumulation always converges on the next cycle.
    pub fn on_remote_manifest_page(
        &mut self,
        peer_id: &str,
        files: Vec<FileEntry>,
        page: u32,
        pages: u32,
    ) -> Option<Vec<RemoteAction>> {
        if pages <= 1 {
            self.manifest_pages.remove(peer_id);
            return Some(self.on_remote_manifest(peer_id, files));
        }
        if page >= pages {
            crate::diag(format!(
                "ignoring manifest page {page} of {pages} from peer {peer_id}: past the announced total"
            ));
            self.manifest_pages.remove(peer_id);
            return None;
        }
        if page == 0 {
            self.manifest_pages.insert(
                peer_id.to_string(),
                ManifestPages {
                    total: pages,
                    next: 1,
                    files,
                },
            );
            return None;
        }
        let Some(acc) = self.manifest_pages.get_mut(peer_id) else {
            // No accumulation in progress (page 0 was lost, or this
            // is a retransmit after a reconnect): wait for a fresh
            // page 0 instead of guessing where this page belongs.
            crate::diag(format!(
                "ignoring manifest page {page} of {pages} from peer {peer_id}: no page 0 seen"
            ));
            return None;
        };
        if page != acc.next || pages != acc.total {
            crate::diag(format!(
                "dropping paged manifest from peer {peer_id}: page {page} of {pages} arrived out of order (expected page {} of {})",
                acc.next, acc.total
            ));
            self.manifest_pages.remove(peer_id);
            return None;
        }
        acc.files.extend(files);
        acc.next += 1;
        if acc.next < acc.total {
            return None;
        }
        let acc = self.manifest_pages.remove(peer_id).unwrap();
        Some(self.on_remote_manifest(peer_id, acc.files))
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
        // Round 2, #34: a Windows reserved device name can never be
        // created on the receiving end — refuse the transfer before
        // any bytes arrive, and say so in the log.
        if is_windows_reserved_name(&entry.path) {
            crate::diag(format!(
                "refusing reserved file name from peer {}: {}",
                peer_id, entry.path
            ));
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
        } else {
            // No scanned entry — but the file may exist on disk,
            // created since the last scan (Round 2, #32). If it
            // already holds the remote content, ignore the transfer;
            // if it holds different content, start it — the commit
            // re-checks the disk and preserves the local version as
            // a conflict file. An unreadable file fails closed: no
            // transfer is started over content we cannot verify.
            match self.disk_state(&entry.path) {
                DiskState::Present(disk) => {
                    if disk.hash == entry.hash {
                        return MetaDecision::Ignore;
                    }
                }
                DiskState::Unreadable => return MetaDecision::Ignore,
                DiskState::Absent => {}
            }
        }
        // Round 2, #34: a symlinked local file must fail closed here
        // too — the scanned entry above says the file exists, but the
        // disk copy is a link whose target sits outside the root.
        // Starting the transfer would only waste it: `on_remote_done`
        // refuses the commit anyway (DiskState::Unreadable).
        if matches!(self.disk_state(&entry.path), DiskState::Unreadable) {
            return MetaDecision::Ignore;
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
            Err(e) => {
                let _ = std::fs::remove_file(&inc.tmp_path);
                // Round 2, #42: the received bytes could not even be
                // read back — a disk failure, not a checksum failure.
                return DoneDecision::CommitFailed {
                    reason: format!("could not re-hash received file: {e}"),
                };
            }
        };
        if actual != entry.hash {
            let _ = std::fs::remove_file(&inc.tmp_path);
            return DoneDecision::Mismatch;
        }
        let dest = match join_under(&self.root, &entry.path) {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_file(&inc.tmp_path);
                // Round 2, #42: the path is refused (symlink) — a
                // commit failure, not a checksum failure.
                return DoneDecision::CommitFailed {
                    reason: format!("refusing unsafe path: {e}"),
                };
            }
        };
        // Conflict check, against the current disk file: a divergence
        // means the remote version still wins the main path, but the
        // local version must be preserved first. Fail closed when the
        // preserve copy fails — never overwrite a local edit we could
        // not save. And fail closed when the disk file cannot be read
        // at all (Round 2, #32): its content is unknown, so the
        // transfer is dropped and retried on the next manifest
        // exchange instead of overwriting something unverifiable.
        let now_ms = crate::now_ms();
        let mut conflict_path: Option<String> = None;
        match self.disk_state(&entry.path) {
            DiskState::Absent => {}
            DiskState::Unreadable => {
                crate::diag(format!(
                    "dropping transfer for {}: local file unreadable, cannot verify overwrite",
                    entry.path
                ));
                let _ = std::fs::remove_file(&inc.tmp_path);
                // Round 2, #42: the disk refused the read — a commit
                // failure, not a checksum failure.
                return DoneDecision::CommitFailed {
                    reason: "local file unreadable, cannot verify overwrite".to_string(),
                };
            }
            DiskState::Present(current) => match classify(&self.agreed, &current, entry) {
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
                    // Round 2, #42: obsolete, not failed — never a
                    // hash or disk failure in the log.
                    return DoneDecision::Stale;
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
                        return DoneDecision::CommitFailed {
                            reason: format!("conflict preserve failed: {e}"),
                        };
                    }
                },
            },
        }
        // Round 2, #34: on a case-insensitive filesystem this rename
        // would silently overwrite a file whose name differs only by
        // case or Unicode normalisation. Refuse the commit and keep
        // the existing file; the next manifest exchange re-drives it.
        if let Some(existing) = case_conflict_on_disk(&dest) {
            crate::diag(format!(
                "refusing commit for {}: name conflicts with existing file {existing} (case or Unicode normalisation); keeping the existing file",
                entry.path
            ));
            let _ = std::fs::remove_file(&inc.tmp_path);
            // Round 2, #42: the disk refused the name — a commit
            // failure, not a checksum failure.
            return DoneDecision::CommitFailed {
                reason: format!(
                    "name conflicts with existing file {existing} (case or Unicode normalisation); keeping the existing file"
                ),
            };
        }
        if let Some(parent) = dest.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let _ = std::fs::remove_file(&inc.tmp_path);
                return DoneDecision::CommitFailed {
                    reason: format!("could not create parent directory: {e}"),
                };
            }
        }
        if let Err(e) = std::fs::rename(&inc.tmp_path, &dest) {
            let _ = std::fs::remove_file(&inc.tmp_path);
            return DoneDecision::CommitFailed {
                reason: format!("could not move file into place: {e}"),
            };
        }
        set_mtime(&dest, entry.mtime_ms);
        self.local.insert(entry.path.clone(), entry.clone());
        self.record_agreed(entry);
        self.tombstones.remove(&entry.path);
        self.recreated.remove(&entry.path);
        self.files_synced += 1;
        match conflict_path {
            Some(cp) => {
                self.record_conflict(&entry.path, cp.clone(), ConflictKind::Edit, now_ms);
                DoneDecision::CommittedWithConflict { conflict_path: cp }
            }
            None => DoneDecision::Committed,
        }
    }

    /// A FileDelete arrived: delete our copy when it still holds the
    /// version the delete targets. `target_hash` is the hash the
    /// sender's delete carries (the last content both sides agreed
    /// on, Round 2, #32); None from an older peer, which falls back
    /// to the agreement rule below.
    ///
    /// The decision is made against the file as it is on disk right
    /// now, not the last scan: a file created or edited since the
    /// scan is never silently deleted. When our copy was modified
    /// since agreement (or we created it independently — no
    /// agreement exists for the path), the local version is first
    /// preserved as a conflict file and the delete is then applied
    /// (Phase 2, #4): a remote delete never silently discards a
    /// local edit. When the file was deleted locally and recreated
    /// since, and the delete targets the old version, the delete is
    /// stale for the current incarnation and is ignored outright.
    /// The manifest is only updated after the disk delete succeeds:
    /// a locked or permission-denied file stays, and the delete is
    /// re-driven on the next manifest exchange. `deleted_ms` no
    /// longer decides the outcome — agreement does, so a skewed
    /// clock cannot delete a just-edited file — but the parameter
    /// stays: the peer's delete timestamp is still part of the wire
    /// message.
    pub fn on_remote_delete(
        &mut self,
        path: &str,
        _deleted_ms: u64,
        target_hash: Option<&str>,
    ) -> DeleteOutcome {
        if !validate_rel_path(path) {
            return DeleteOutcome::NotFound;
        }
        // Re-check the disk, not the last scan: the file may have
        // been created or edited since the scanner last ran, and
        // the scanned manifest is stale for it.
        let current = match self.disk_state(path) {
            DiskState::Absent => {
                // Nothing on disk: the delete is already achieved.
                // Drop a stale manifest entry if the file vanished
                // after the scan; a path we never knew stays
                // NotFound, as before.
                self.recreated.remove(path);
                if self.local.remove(path).is_some() {
                    return DeleteOutcome::Deleted;
                }
                return DeleteOutcome::NotFound;
            }
            DiskState::Unreadable => {
                // Cannot verify what is on disk: fail closed. The
                // file is kept and the manifest is unchanged, so
                // the delete is re-driven on the next manifest
                // exchange instead of deleting content we could
                // not even read.
                crate::diag(format!(
                    "remote delete deferred for {path}: local file unreadable"
                ));
                return DeleteOutcome::DeleteFailed;
            }
            DiskState::Present(e) => e,
        };
        // A delete aimed at an old version must not kill a file
        // that was deleted locally and recreated since: when the
        // target is known and the disk copy no longer holds it, the
        // delete is stale for the current incarnation. (With no
        // target — an older peer — the #4 conflict route below
        // still preserves the recreated content, so nothing is
        // silently lost either way.)
        if self.recreated.contains(path) {
            if let Some(target) = target_hash {
                if current.hash != target {
                    return DeleteOutcome::Stale;
                }
            }
        }
        // Does the delete target the version we hold? With a target
        // hash, that is the whole question. Without one, the
        // agreement history decides, as before.
        let diverged = match target_hash {
            Some(target) => current.hash != target,
            None => match self.agreed.get(path).and_then(|h| h.last()) {
                Some(latest) => current.hash != latest.hash,
                None => true,
            },
        };
        if !diverged {
            let full = match join_under(&self.root, path) {
                Ok(p) => p,
                Err(_) => return DeleteOutcome::NotFound,
            };
            match std::fs::remove_file(&full) {
                Ok(()) => {}
                // Vanished between the disk check and the remove:
                // the delete is already achieved.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    crate::diag(format!("remote delete failed for {path}: {e}"));
                    return DeleteOutcome::DeleteFailed;
                }
            }
            self.local.remove(path);
            self.recreated.remove(path);
            return DeleteOutcome::Deleted;
        }
        let now_ms = crate::now_ms();
        match self.preserve_conflict(path, now_ms) {
            Ok(Some(cp)) => {
                let full = match join_under(&self.root, path) {
                    Ok(p) => p,
                    Err(_) => return DeleteOutcome::NotFound,
                };
                match std::fs::remove_file(&full) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        // The conflict file already holds our
                        // version, but the main file could not be
                        // removed: keep the manifest entry so the
                        // delete is retried. (The retry preserves
                        // again, so a persistently locked file can
                        // accumulate one conflict file per retry —
                        // data-safe, but noisy; see the PR notes.)
                        crate::diag(format!("remote delete failed for {path}: {e}"));
                        return DeleteOutcome::DeleteFailed;
                    }
                }
                self.local.remove(path);
                self.recreated.remove(path);
                self.record_conflict(path, cp.clone(), ConflictKind::Delete, now_ms);
                DeleteOutcome::ConflictDeleted { conflict_path: cp }
            }
            Ok(None) => {
                // File already gone from disk: just drop the entry.
                self.local.remove(path);
                self.recreated.remove(path);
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
/// swallowed per file. `keep` is the set of temp file names the
/// restored resume index still needs (Round 2, #38): those are
/// checkpoints, not orphans, and must survive startup cleanup.
pub fn cleanup_stale_parts(root: &Path, keep: &HashSet<String>) -> usize {
    let dir = root.join(FILE_TMP_DIR);
    // Round 2, #34: a symlinked tmp dir would redirect the deletes
    // below outside the root — leave it alone. A fresh tmp dir is
    // created by the first transfer; the scan treats a symlinked
    // directory as uncertain, so nothing under it is synced anyway.
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // Round 2, #38: a temp file the restored resume index still
        // needs is a checkpoint, not an orphan.
        let keep_it = entry.file_name().to_str().is_some_and(|n| keep.contains(n));
        if path.extension().is_some_and(|ext| ext == "part")
            && !keep_it
            && std::fs::remove_file(&path).is_ok()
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

    /// Build a ScanReport from a hand-made manifest (tests that feed
    /// the engine a manifest directly instead of scanning a dir).
    fn report(manifest: BTreeMap<String, FileEntry>) -> ScanReport {
        ScanReport {
            manifest,
            ..Default::default()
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
    fn paged_manifest_accumulates_until_the_last_page() {
        // Round 2, #36: pages 0..n arrive in order; only the last
        // page produces actions, and the actions cover the union of
        // all pages — a single page is never treated as the peer's
        // whole manifest.
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        let a = entry_for("a.txt", b"aaa", 1000);
        let b = entry_for("b.txt", b"bbb", 1000);
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        let actions = eng
            .on_remote_manifest_page("peer", vec![b.clone()], 1, 2)
            .expect("last page completes the manifest");
        assert_eq!(
            actions,
            vec![
                RemoteAction::Download("a.txt".to_string()),
                RemoteAction::Download("b.txt".to_string()),
            ]
        );
    }

    #[test]
    fn paged_manifest_single_page_delegates() {
        // pages <= 1 is a complete manifest, not a page: it is
        // processed immediately, and any stale accumulation for the
        // peer is dropped.
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        let a = entry_for("a.txt", b"aaa", 1000);
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        let actions = eng
            .on_remote_manifest_page("peer", vec![a.clone()], 0, 1)
            .expect("a single-page manifest completes at once");
        assert_eq!(actions, vec![RemoteAction::Download("a.txt".to_string())]);
    }

    #[test]
    fn paged_manifest_out_of_order_page_drops_accumulation() {
        // A page that arrives without its page 0, or out of order,
        // drops the accumulation instead of guessing — the next page
        // 0 restarts it, and the sender re-sends the whole manifest
        // every 60 s.
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        let a = entry_for("a.txt", b"aaa", 1000);
        let b = entry_for("b.txt", b"bbb", 1000);
        // Page 1 with no page 0: ignored, nothing accumulated.
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![b.clone()], 1, 2),
            None
        );
        // Page 0, then page 0 again (a retransmit): the second page
        // 0 restarts the accumulation.
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        // A page past the announced total drops the accumulation.
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![b.clone()], 2, 2),
            None
        );
        // A fresh page 0 after the drop completes normally.
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        let actions = eng
            .on_remote_manifest_page("peer", vec![b.clone()], 1, 2)
            .expect("last page completes the manifest");
        assert_eq!(
            actions,
            vec![
                RemoteAction::Download("a.txt".to_string()),
                RemoteAction::Download("b.txt".to_string()),
            ]
        );
    }

    #[test]
    fn paged_manifest_accumulation_cleared_on_root_switch() {
        // A half-received paged manifest belongs to the old folder:
        // after set_root it must not complete against the new one.
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        let a = entry_for("a.txt", b"aaa", 1000);
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 0, 2),
            None
        );
        eng.set_root(tmp_root());
        // The old page 1 is now orphaned (no page 0 seen under the
        // new root): ignored, and nothing is downloaded.
        assert_eq!(
            eng.on_remote_manifest_page("peer", vec![a.clone()], 1, 2),
            None
        );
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
    fn name_conflict_key_matches_case_and_nfc_nfd() {
        // Round 2, #34: case and Unicode normalisation are both
        // folded — "é" precomposed (NFC, as Windows/Linux store it)
        // and "e" + combining acute (NFD, as macOS stores it) are
        // the same file, as are two spellings differing only by case.
        assert_eq!(
            name_conflict_key("Notes.txt"),
            name_conflict_key("notes.txt")
        );
        assert_eq!(
            name_conflict_key("NOTES.TXT"),
            name_conflict_key("notes.txt")
        );
        assert_eq!(
            name_conflict_key("café.txt"),
            name_conflict_key("cafe\u{301}.txt")
        );
        assert_ne!(
            name_conflict_key("notes.txt"),
            name_conflict_key("notes2.txt")
        );
        assert_ne!(name_conflict_key("a/b.txt"), name_conflict_key("a/c.txt"));
    }

    #[test]
    fn windows_reserved_names_detected() {
        // Round 2, #34: the stem (up to the first dot) decides, any
        // component, case-insensitively. COM0/LPT0 and COM10 are not
        // reserved; ordinary names containing the letters are fine.
        assert!(is_windows_reserved_name("CON"));
        assert!(is_windows_reserved_name("CON.txt"));
        assert!(is_windows_reserved_name("sub/AUX.md"));
        assert!(is_windows_reserved_name("NUL"));
        assert!(is_windows_reserved_name("com1"));
        assert!(is_windows_reserved_name("LPT9.dat"));
        assert!(is_windows_reserved_name("prn.txt"));
        assert!(!is_windows_reserved_name("COM0"));
        assert!(!is_windows_reserved_name("LPT0"));
        assert!(!is_windows_reserved_name("COM10.txt"));
        assert!(!is_windows_reserved_name("concert.txt"));
        assert!(!is_windows_reserved_name("my-con.txt"));
        assert!(!is_windows_reserved_name("notes.txt"));
    }

    #[test]
    fn scan_skips_case_conflicting_and_reserved_files() {
        let root = tmp_root();
        write_file(&root, "Notes.txt", "upper spelling");
        write_file(&root, "ok.txt", "fine");
        // Exercise the full scanner wherever these names are representable.
        // Feed impossible entries through the incremental scanner otherwise.
        let case_sensitive = !root.join("notes.txt").exists();
        if case_sensitive {
            write_file(&root, "notes.txt", "lower spelling");
        }
        if !cfg!(windows) {
            write_file(&root, "CON.txt", "reserved");
            write_file(&root, "aux.md", "reserved too");
        }
        let mut report = scan_dir(&root, None).unwrap();
        let mut seen = report
            .manifest
            .keys()
            .map(|p| (name_conflict_key(p), p.clone()))
            .collect();
        if !case_sensitive {
            scan_changed_file(&root, "notes.txt", &mut report, &mut seen);
        }
        if cfg!(windows) {
            for name in ["CON.txt", "aux.md"] {
                scan_changed_file(&root, name, &mut report, &mut seen);
            }
        }
        assert_eq!(report.manifest.len(), 2);
        assert!(report.manifest.contains_key("ok.txt"));
        assert!(
            report.manifest.contains_key("Notes.txt") ^ report.manifest.contains_key("notes.txt"),
            "exactly one spelling of the pair syncs"
        );
        let conflicts: Vec<&SkippedFile> = report
            .skipped
            .iter()
            .filter(|s| s.kind == SkipKind::NameConflict)
            .collect();
        assert_eq!(conflicts.len(), 3, "{conflicts:?}");
        for s in &conflicts {
            assert!(
                report.is_uncertain(&s.path),
                "{} should be uncertain",
                s.path
            );
        }
        // The skipped pair member is not a deletion: feeding the
        // scan to the engine tombstones nothing.
        let mut eng = FileEngine::new(root.clone());
        let changes = eng.on_local_scan(report, 1000);
        assert!(changes.iter().all(|c| matches!(c, LocalChange::Upsert(_))));
        assert!(eng.tombstones().is_empty());
    }

    #[test]
    fn scan_skips_nfd_nfc_conflict() {
        // Round 2, #34: the same logical name in NFD (macOS) and NFC
        // (Windows/Linux) spellings collides exactly like a case
        // collision — one syncs, the other is skipped.
        let root = tmp_root();
        write_file(&root, "café.txt", "nfc spelling");
        write_file(&root, "cafe\u{301}.txt", "nfd spelling");
        write_file(&root, "ok.txt", "fine");
        let report = scan_dir(&root, None).unwrap();
        assert_eq!(report.manifest.len(), 2);
        assert!(report.manifest.contains_key("ok.txt"));
        assert_eq!(
            report
                .skipped
                .iter()
                .filter(|s| s.kind == SkipKind::NameConflict)
                .count(),
            1
        );
    }

    #[test]
    fn commit_refuses_case_conflicting_name() {
        // Round 2, #34: the peer sends "notes.txt" while "Notes.txt"
        // is on disk. The commit is refused (CommitFailed, Round 2
        // #42 — a refused name is a disk failure, not a hash
        // failure), the existing file is kept byte-for-byte, and no
        // second file appears.
        let root = tmp_root();
        write_file(&root, "Notes.txt", "local notes");
        let mut eng = FileEngine::new(root.clone());
        let m = scan_dir(&root, None).unwrap().manifest;
        eng.on_local_scan(report(m), 1000);
        let entry = entry_for("notes.txt", b"peer notes", 2000);
        assert_eq!(
            eng.on_remote_meta("peer", &entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "notes.txt", 0, b"peer notes"),
            ChunkDecision::Appended
        );
        assert!(matches!(
            eng.on_remote_done("peer", &entry),
            DoneDecision::CommitFailed { reason } if reason.contains("name conflicts")
        ));
        assert_eq!(
            std::fs::read(root.join("Notes.txt")).unwrap(),
            b"local notes"
        );
        // On case-insensitive volumes both paths resolve to the original.
        assert!(!std::fs::read_dir(&root)
            .unwrap()
            .any(|item| item.unwrap().file_name() == "notes.txt"));
    }

    #[test]
    fn receive_refuses_reserved_name() {
        // Round 2, #34: a FileMeta for a Windows reserved name is
        // ignored before any bytes arrive.
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        let entry = entry_for("CON.txt", b"data", 1000);
        assert_eq!(eng.on_remote_meta("peer", &entry), MetaDecision::Ignore);
        let entry = entry_for("sub/com1", b"data", 1000);
        assert_eq!(eng.on_remote_meta("peer", &entry), MetaDecision::Ignore);
    }

    #[test]
    fn case_conflict_on_disk_spots_variants() {
        let root = tmp_root();
        write_file(&root, "Notes.txt", "x");
        assert_eq!(
            case_conflict_on_disk(&root.join("notes.txt")).as_deref(),
            Some("Notes.txt")
        );
        assert_eq!(case_conflict_on_disk(&root.join("Notes.txt")), None);
        assert_eq!(case_conflict_on_disk(&root.join("other.txt")), None);
        // NFC/NFD variants count too.
        write_file(&root, "café.txt", "x");
        assert_eq!(
            case_conflict_on_disk(&root.join("cafe\u{301}.txt")).as_deref(),
            Some("café.txt")
        );
    }

    #[test]
    #[cfg(unix)]
    fn join_under_refuses_symlink_escape() {
        // Round 2, #34: a symlinked directory inside the root must
        // not redirect a file operation outside it — not through a
        // linked directory, and not through a linked file itself.
        use std::os::unix::fs::symlink;
        let root = tmp_root();
        let outside = tmp_root();
        write_file(&outside, "secret.txt", "outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        symlink(outside.clone(), root.join("link")).unwrap();
        assert!(join_under(&root, "link/secret.txt").is_err());
        assert!(join_under(&root, "real/file.txt").is_ok());
        symlink(outside.join("secret.txt"), root.join("shortcut.txt")).unwrap();
        assert!(join_under(&root, "shortcut.txt").is_err());
        // Reading through the link is refused the same way.
        assert!(read_chunk(&root, "link/secret.txt", 0).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_local_file_is_unreadable_not_absent() {
        // Round 2, #34: a local file replaced by a symlink fails
        // closed everywhere — a new remote version is not received
        // over content that cannot be verified, and a remote delete
        // fails instead of dropping the manifest entry as if the
        // file were gone.
        use std::os::unix::fs::symlink;
        let root = tmp_root();
        let outside = tmp_root();
        write_file(&outside, "target.txt", "v1");
        let entry = write_file(&root, "k.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(entry.path.clone(), entry.clone())].into()), 1000);
        assert!(eng
            .on_remote_manifest("peer", vec![entry.clone()])
            .is_empty());
        std::fs::remove_file(root.join("k.txt")).unwrap();
        symlink(outside.join("target.txt"), root.join("k.txt")).unwrap();
        let remote = entry_for("k.txt", b"v2", entry.mtime_ms + 1000);
        assert_eq!(eng.on_remote_meta("peer", &remote), MetaDecision::Ignore);
        assert_eq!(
            eng.on_remote_delete("k.txt", entry.mtime_ms + 2000, None),
            DeleteOutcome::DeleteFailed
        );
        assert!(eng.local_entry("k.txt").is_some());
    }

    #[test]
    #[cfg(unix)]
    fn canonical_root_resolves_symlinked_root() {
        // Round 2, #34: the engine's trusted root is the canonical
        // directory, not the symlink the user picked.
        use std::os::unix::fs::symlink;
        let real = tmp_root();
        write_file(&real, "a.txt", "hi");
        let link_parent = tmp_root();
        let link = link_parent.join("folder-link");
        symlink(real.clone(), &link).unwrap();
        let eng = FileEngine::new(link);
        assert_eq!(eng.root(), std::fs::canonicalize(&real).unwrap().as_path());
        let m = scan_dir(eng.root(), None).unwrap().manifest;
        assert_eq!(m.len(), 1);
        assert!(m.contains_key("a.txt"));
    }

    #[test]
    fn scan_diff_detects_upsert_and_delete() {
        let root = tmp_root();
        write_file(&root, "a.txt", "hello");
        let r1 = scan_dir(&root, None).unwrap();
        assert!(r1.skipped.is_empty());
        let m1 = r1.manifest;
        assert_eq!(m1.len(), 1);
        let mut eng = FileEngine::new(root.clone());
        let changes = eng.on_local_scan(report(m1.clone()), 1000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Upsert(e) if e.path == "a.txt"));

        // No change on a rescan.
        let m2 = scan_dir(&root, Some(&m1)).unwrap().manifest;
        assert!(eng.on_local_scan(report(m2), 2000).is_empty());

        // Modify, then delete.
        write_file(&root, "a.txt", "hello world, longer");
        let m3 = scan_dir(&root, Some(&m1)).unwrap().manifest;
        let changes = eng.on_local_scan(report(m3.clone()), 3000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Upsert(e) if e.path == "a.txt"));
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let m4 = scan_dir(&root, Some(&m3)).unwrap().manifest;
        let changes = eng.on_local_scan(report(m4), 4000);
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
                deleted_ms: 1500,
                target_hash: None,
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
        eng.on_local_scan(report([(entry.path.clone(), entry.clone())].into()), 1000);
        match eng.on_remote_delete("k.txt", entry.mtime_ms - 1000, None) {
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
        eng.on_local_scan(report([(entry.path.clone(), entry.clone())].into()), 1000);
        assert!(eng
            .on_remote_manifest("peer", vec![entry.clone()])
            .is_empty());
        assert_eq!(
            eng.on_remote_delete("k.txt", entry.mtime_ms + 1000, None),
            DeleteOutcome::Deleted
        );
        assert!(!root.join("k.txt").exists());
        assert_eq!(eng.conflicts, 0);
        assert_eq!(
            eng.on_remote_delete("nope.txt", 9999, None),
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
        assert_eq!(cleanup_stale_parts(&root, &HashSet::new()), 2);
        assert!(!tmp.join("peer-0123456789abcdef.part").exists());
        assert!(!tmp.join("peer-fedcba9876543210.part").exists());
        assert!(tmp.join("keep.txt").exists());
        // Second run: nothing left to remove.
        assert_eq!(cleanup_stale_parts(&root, &HashSet::new()), 0);
    }

    #[test]
    fn cleanup_stale_parts_missing_tmp_dir_is_zero() {
        let root = tmp_root();
        assert_eq!(cleanup_stale_parts(&root, &HashSet::new()), 0);
    }

    #[test]
    fn cleanup_stale_parts_keeps_restored_tmp_files() {
        // Round 2, #38: a `.part` the restored resume index still
        // needs is a checkpoint, not an orphan.
        let root = tmp_root();
        let tmp = root.join(FILE_TMP_DIR);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("peer-0123456789abcdef.part"), b"checkpoint").unwrap();
        std::fs::write(tmp.join("peer-fedcba9876543210.part"), b"orphan").unwrap();
        let keep: HashSet<String> = ["peer-0123456789abcdef.part".to_string()]
            .into_iter()
            .collect();
        assert_eq!(cleanup_stale_parts(&root, &keep), 1);
        assert!(tmp.join("peer-0123456789abcdef.part").exists());
        assert!(!tmp.join("peer-fedcba9876543210.part").exists());
    }

    /// Start an incoming transfer and feed it `content` bytes, so the
    /// engine holds a resume checkpoint for `entry`.
    fn start_incoming(eng: &mut FileEngine, peer: &str, entry: &FileEntry, content: &[u8]) {
        assert_eq!(
            eng.on_remote_meta(peer, entry),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk(peer, &entry.path, 0, content),
            ChunkDecision::Appended
        );
    }

    #[test]
    fn snapshot_restore_round_trip() {
        // Round 2, #38: tombstones + agreement history + the resume
        // index survive a snapshot/restore across engines on the
        // same root, including a serde round-trip of the stored JSON.
        let root = tmp_root();
        let local = write_file(&root, "kept.txt", "agreed content");
        let mut eng = FileEngine::new(root.clone());
        eng.tombstones.insert("gone.txt".to_string(), 1000);
        eng.record_agreed(&local);
        let remote = FileEntry {
            path: "big.bin".to_string(),
            size: 100,
            hash: "a".repeat(64),
            mtime_ms: 2000,
        };
        start_incoming(&mut eng, "peer", &remote, b"hello");
        let snap = eng.snapshot();
        assert_eq!(snap.version, FILESYNC_STATE_VERSION);
        assert_eq!(snap.tombstones.len(), 1);
        assert_eq!(snap.agreed.len(), 1);
        assert_eq!(snap.resume.len(), 1);
        assert_eq!(snap.resume[0].received, 5);
        // The stored form is JSON: prove it round-trips.
        let bytes = serde_json::to_vec(&snap).unwrap();
        let snap: FileSyncState = serde_json::from_slice(&bytes).unwrap();

        let mut eng2 = FileEngine::new(root.clone());
        let report = eng2.restore(snap).expect("same root, version 1 restores");
        assert_eq!(report.tombstones, 1);
        assert_eq!(report.agreed, 1);
        assert_eq!(report.resumed, 1);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.tmp_names.len(), 1);
        assert_eq!(eng2.tombstones().get("gone.txt"), Some(&1000));
        assert_eq!(eng2.resume_entries().len(), 1);
        assert_eq!(eng2.resume_entries()[0].received, 5);
        // The checkpoint is live: the engine would offer it as the
        // resume offset once the peer's manifest lists the version.
        eng2.remote.insert(
            "peer".to_string(),
            [("big.bin".to_string(), remote)].into_iter().collect(),
        );
        assert_eq!(eng2.resume_offset("peer", "big.bin"), 5);
    }

    #[test]
    fn restore_skips_missing_tmp_file() {
        // Round 2, #38: the resume index says a transfer is in
        // progress, but its temp file is gone — the entry is dropped
        // and the transfer restarts from 0 on the next cycle.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        let remote = FileEntry {
            path: "big.bin".to_string(),
            size: 100,
            hash: "a".repeat(64),
            mtime_ms: 2000,
        };
        start_incoming(&mut eng, "peer", &remote, b"hello");
        let snap = eng.snapshot();
        let tmp_name = snap.resume[0].tmp_name.clone();
        std::fs::remove_file(root.join(FILE_TMP_DIR).join(&tmp_name)).unwrap();
        let mut eng2 = FileEngine::new(root);
        let report = eng2.restore(snap).expect("restore");
        assert_eq!(report.resumed, 0);
        assert_eq!(report.skipped, 1);
        assert!(eng2.resume_entries().is_empty());
    }

    #[test]
    fn restore_clamps_received_to_disk() {
        // Round 2, #38: `received` is clamped to the tmp file's
        // actual length, both ways — a counter ahead of the disk
        // truncates the file back, and a counter behind the disk is
        // not trusted over what is provably there.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        let a = FileEntry {
            path: "a.bin".to_string(),
            size: 100,
            hash: "a".repeat(64),
            mtime_ms: 2000,
        };
        let b = FileEntry {
            path: "b.bin".to_string(),
            size: 100,
            hash: "b".repeat(64),
            mtime_ms: 2000,
        };
        start_incoming(&mut eng, "peer", &a, &[b'x'; 50]);
        start_incoming(&mut eng, "peer", &b, &[b'y'; 60]);
        let mut snap = eng.snapshot();
        // Resume entries sort by (peer, path): [a.bin, b.bin].
        assert_eq!(snap.resume[0].path, "a.bin");
        assert_eq!(snap.resume[1].path, "b.bin");
        // A: disk shorter than the counter (50 bytes claimed, 20 on
        // disk) — restore keeps 20.
        std::fs::write(
            root.join(FILE_TMP_DIR).join(&snap.resume[0].tmp_name),
            [b'x'; 20],
        )
        .unwrap();
        // B: disk longer than the counter (stale 50 vs 60 on disk) —
        // restore truncates the file back to 50.
        snap.resume[1].received = 50;
        let mut eng2 = FileEngine::new(root.clone());
        let report = eng2.restore(snap).expect("restore");
        assert_eq!(report.resumed, 2);
        assert_eq!(report.skipped, 0);
        let incoming = &eng2.incoming;
        assert_eq!(
            incoming
                .get(&("peer".to_string(), "a.bin".to_string()))
                .unwrap()
                .received,
            20
        );
        assert_eq!(
            incoming
                .get(&("peer".to_string(), "b.bin".to_string()))
                .unwrap()
                .received,
            50
        );
        assert_eq!(
            std::fs::metadata(
                root.join(FILE_TMP_DIR)
                    .join(&eng2.resume_entries()[0].tmp_name)
            )
            .unwrap()
            .len(),
            20
        );
        assert_eq!(
            std::fs::metadata(
                root.join(FILE_TMP_DIR)
                    .join(&eng2.resume_entries()[1].tmp_name)
            )
            .unwrap()
            .len(),
            50
        );
    }

    #[test]
    fn restore_rejects_bad_version_and_root() {
        // Round 2, #38: an unknown version or a baseline from
        // another folder restores nothing — never trusted on a guess.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        eng.tombstones.insert("kept.txt".to_string(), 1000);
        let good = eng.snapshot();
        let mut bad_version = good.clone();
        bad_version.version = 99;
        assert!(eng.restore(bad_version).is_none());
        let mut bad_root = good.clone();
        bad_root.root = "/some/other/folder".to_string();
        assert!(eng.restore(bad_root).is_none());
        // Nothing was applied.
        assert_eq!(eng.tombstones().get("kept.txt"), Some(&1000));
        assert!(eng.resume_entries().is_empty());
    }

    #[test]
    fn restore_rejects_invalid_entries() {
        // Round 2, #38: a corrupt baseline cannot smuggle a bad
        // path, a bad hash, an oversize file, or a tmp name that
        // escapes the tmp dir into the engine — each bad entry is
        // skipped, the valid one still restores.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        let good_entry = FileEntry {
            path: "good.bin".to_string(),
            size: 100,
            hash: "c".repeat(64),
            mtime_ms: 2000,
        };
        start_incoming(&mut eng, "peer", &good_entry, b"hello");
        let mut snap = eng.snapshot();
        let good = snap.resume.pop().unwrap();
        let bad_path = ResumeEntry {
            path: "../evil.txt".to_string(),
            ..good.clone()
        };
        let bad_hash = ResumeEntry {
            hash: "xyz".to_string(),
            ..good.clone()
        };
        let bad_size = ResumeEntry {
            size: MAX_FILE_BYTES + 1,
            ..good.clone()
        };
        let bad_tmp = ResumeEntry {
            tmp_name: "../evil.part".to_string(),
            ..good.clone()
        };
        snap.resume = vec![bad_path, bad_hash, bad_size, bad_tmp, good];
        // A bad agreed entry (path mismatch) is dropped too.
        snap.agreed.insert(
            "kept.txt".to_string(),
            vec![FileEntry {
                path: "other.txt".to_string(),
                size: 1,
                hash: "d".repeat(64),
                mtime_ms: 1,
            }],
        );
        snap.tombstones.insert("../evil.txt".to_string(), 1000);
        let mut eng2 = FileEngine::new(root);
        let report = eng2.restore(snap).expect("restore");
        assert_eq!(report.resumed, 1);
        assert_eq!(report.skipped, 4);
        assert_eq!(report.tombstones, 0);
        assert_eq!(report.agreed, 0);
        assert_eq!(eng2.resume_entries()[0].path, "good.bin");
    }

    #[test]
    fn set_root_clears_tombstones() {
        // Round 2, #38: the old folder's tombstones die with the
        // switch — they were snapshotted to disk by the caller.
        let root = tmp_root();
        let other = tmp_root();
        let mut eng = FileEngine::new(root);
        eng.tombstones.insert("gone.txt".to_string(), 1000);
        eng.record_agreed(&FileEntry {
            path: "kept.txt".to_string(),
            size: 1,
            hash: "e".repeat(64),
            mtime_ms: 1,
        });
        eng.set_root(other);
        assert!(eng.tombstones().is_empty());
        assert!(eng.agreed.is_empty());
        assert!(eng.incoming.is_empty());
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
        let m_a = scan_dir(&root_a, None).unwrap().manifest;
        let m_b = scan_dir(&root_b, None).unwrap().manifest;
        eng_a.on_local_scan(report(m_a.clone()), 1000);
        eng_b.on_local_scan(report(m_b.clone()), 1000);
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
        let m_a2 = scan_dir(&root_a, Some(&m_a)).unwrap().manifest;
        let m_b2 = scan_dir(&root_b, Some(&m_b)).unwrap().manifest;
        eng_a.on_local_scan(report(m_a2.clone()), 2000);
        eng_b.on_local_scan(report(m_b2.clone()), 2000);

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
        let m_a3 = scan_dir(&root_a, Some(&m_a2)).unwrap().manifest;
        let changes = eng_a.on_local_scan(report(m_a3.clone()), 3000);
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
        let m_a4 = scan_dir(&root_a, Some(&m_a3)).unwrap().manifest;
        assert!(eng_a.on_local_scan(report(m_a4.clone()), 4000).is_empty());
        let m_b4 = scan_dir(&root_b, Some(&m_b2)).unwrap().manifest;
        assert!(eng_b.on_local_scan(report(m_b4.clone()), 4000).is_empty());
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
        eng.on_local_scan(report([(v0.path.clone(), v0.clone())].into()), 1000);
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
        eng.on_local_scan(report([(v0.path.clone(), v0.clone())].into()), 1000);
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
        eng.on_local_scan(report([(v0.path.clone(), v0.clone())].into()), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        write_file(&root, "f.txt", "local edit");
        let mut prev = BTreeMap::new();
        prev.insert(v0.path.clone(), v0.clone());
        let m = scan_dir(&root, Some(&prev)).unwrap().manifest;
        eng.on_local_scan(report(m), 2000);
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
        eng.on_local_scan(report([(v0.path.clone(), v0.clone())].into()), 1000);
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
        let m_a = scan_dir(&root_a, None).unwrap().manifest;
        let m_b = scan_dir(&root_b, None).unwrap().manifest;
        eng_a.on_local_scan(report(m_a.clone()), 1000);
        eng_b.on_local_scan(report(m_b.clone()), 1000);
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
            let m_a2 = scan_dir(&root_a, None).unwrap().manifest;
            let m_b2 = scan_dir(&root_b, None).unwrap().manifest;
            eng_a.on_local_scan(report(m_a2.clone()), 2000 + round as u64 * 1000);
            eng_b.on_local_scan(report(m_b2.clone()), 2000 + round as u64 * 1000);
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
            let m_a3 = scan_dir(&root_a, None).unwrap().manifest;
            eng_a.on_local_scan(report(m_a3.clone()), 3000 + round as u64 * 1000);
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
            report([(local_entry.path.clone(), local_entry.clone())].into()),
            1000,
        );
        assert!(eng
            .on_remote_manifest("peer", vec![local_entry.clone()])
            .is_empty());
        // Local edit after agreement (rewriting 5 MiB moves the
        // mtime, so the rescan re-hashes instead of reusing).
        let local_edit: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 241 + 7) as u8).collect();
        let edited_entry = write_bytes(&root, "big.bin", &local_edit);
        let m = scan_dir(
            &root,
            Some(&[(local_entry.path.clone(), local_entry.clone())].into()),
        )
        .unwrap()
        .manifest;
        eng.on_local_scan(report(m), 2000);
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
        eng.on_local_scan(report([(v0.path.clone(), v0.clone())].into()), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        // Local edit after agreement, then the peer's version
        // arrives — interrupted halfway, then resumed.
        write_file(&root, "f.txt", "local edit, longer");
        let mut prev = BTreeMap::new();
        prev.insert(v0.path.clone(), v0.clone());
        let m = scan_dir(&root, Some(&prev)).unwrap().manifest;
        eng.on_local_scan(report(m), 2000);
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

    // ---------- Round 2, #31: incomplete scans never delete ----------

    #[test]
    fn incomplete_scan_never_tombstones() {
        // A file absent from the manifest but uncertain (unreadable
        // this round) keeps its last valid entry: no change, no
        // tombstone. The same absence with no uncertainty is a
        // confirmed deletion.
        let root = tmp_root();
        let entry = write_file(&root, "a.txt", "keep me");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(entry.path.clone(), entry.clone())].into()), 1000);

        let mut uncertain = ScanReport::default();
        uncertain.uncertain.insert("a.txt".to_string());
        assert!(eng.on_local_scan(uncertain, 2000).is_empty());
        assert!(eng.tombstones().get("a.txt").is_none());
        assert_eq!(eng.local_entry("a.txt"), Some(&entry));

        let changes = eng.on_local_scan(ScanReport::default(), 3000);
        assert_eq!(changes.len(), 1);
        assert!(matches!(&changes[0], LocalChange::Delete { path, .. } if path == "a.txt"));
        assert_eq!(eng.tombstones().get("a.txt"), Some(&3000));
    }

    #[test]
    fn uncertain_prefix_protects_only_its_subtree() {
        // An unreadable directory keeps the last valid entries for
        // everything under it — and nothing else. "sub" must not
        // protect "sub2" (prefix match is on a path segment).
        let root = tmp_root();
        let a = write_file(&root, "a.txt", "top");
        let b = write_file(&root, "sub/b.txt", "nested");
        let c = write_file(&root, "sub2/c.txt", "sibling dir");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(
            report(
                [
                    (a.path.clone(), a.clone()),
                    (b.path.clone(), b.clone()),
                    (c.path.clone(), c.clone()),
                ]
                .into(),
            ),
            1000,
        );
        let mut rep = ScanReport::default();
        rep.uncertain_prefixes.push("sub".to_string());
        let changes = eng.on_local_scan(rep, 2000);
        assert_eq!(changes.len(), 2);
        assert!(changes
            .iter()
            .any(|c| matches!(c, LocalChange::Delete { path, .. } if path == "a.txt")));
        assert!(changes
            .iter()
            .any(|c| matches!(c, LocalChange::Delete { path, .. } if path == "sub2/c.txt")));
        assert!(!eng.tombstones().contains_key("sub/b.txt"));
        assert_eq!(eng.local_entry("sub/b.txt"), Some(&b));
    }

    #[test]
    fn scan_of_vanished_root_keeps_last_valid_manifest() {
        // The sync folder itself is gone (drive unmounted): the scan
        // reports everything uncertain and the engine tombstones
        // nothing — the peer keeps its copies until the drive
        // returns.
        let root = tmp_root();
        let entry = write_file(&root, "a.txt", "keep me");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(entry.path.clone(), entry.clone())].into()), 1000);
        std::fs::remove_dir_all(&root).unwrap();
        let rep = scan_dir(&root, None).unwrap();
        assert!(rep.incomplete);
        assert!(rep.manifest.is_empty());
        assert!(rep.is_uncertain("a.txt"));
        assert!(eng.on_local_scan(rep, 2000).is_empty());
        assert!(eng.tombstones().is_empty());
        assert_eq!(eng.local_entry("a.txt"), Some(&entry));
    }

    #[test]
    fn oversize_file_is_not_a_delete() {
        // A file that grows over the 256 MiB limit is skipped, never
        // tombstoned: the peer keeps its copy and the last valid
        // entry stays. (Sparse file: instant, no 257 MiB of real
        // writes; the scanner checks size before hashing, so it
        // never reads it.)
        let root = tmp_root();
        let small = write_file(&root, "big.bin", "small at first");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(small.path.clone(), small.clone())].into()), 1000);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("big.bin"))
            .unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(f);
        let rep = scan_dir(&root, None).unwrap();
        assert!(rep.manifest.is_empty());
        assert_eq!(rep.skipped.len(), 1);
        assert_eq!(rep.skipped[0].kind, SkipKind::Oversize);
        assert!(rep.is_uncertain("big.bin"));
        assert!(eng.on_local_scan(rep, 2000).is_empty());
        assert!(eng.tombstones().is_empty());
        assert_eq!(eng.local_entry("big.bin"), Some(&small));
    }

    #[test]
    fn scan_reports_oversize_and_keeps_other_files() {
        // An oversize file does not poison the rest of the scan: the
        // other files still land in the manifest.
        let root = tmp_root();
        write_file(&root, "ok.txt", "fine");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(root.join("huge.bin"))
            .unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(f);
        let rep = scan_dir(&root, None).unwrap();
        assert_eq!(rep.manifest.len(), 1);
        assert!(rep.manifest.contains_key("ok.txt"));
        assert_eq!(rep.skipped.len(), 1);
        assert_eq!(rep.skipped[0].path, "huge.bin");
        assert_eq!(rep.skipped[0].kind, SkipKind::Oversize);
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_directory_keeps_its_former_children() {
        // A synced directory replaced by a symlink (e.g. moved to
        // another drive and linked back) must not orphan its former
        // children: the symlink's path acts as an uncertain prefix,
        // so the files under it keep their last valid entries — and
        // the link is never followed, so the target's files are not
        // synced either.
        let root = tmp_root();
        let b = write_file(&root, "sub/b.txt", "nested");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(b.path.clone(), b.clone())].into()), 1000);
        // The link target lives OUTSIDE the sync folder: its files
        // must never be synced (the link is not followed).
        let target_root = tmp_root();
        std::fs::write(target_root.join("other.txt"), b"target content").unwrap();
        std::fs::remove_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&target_root, root.join("sub")).unwrap();
        let rep = scan_dir(&root, None).unwrap();
        assert!(!rep.manifest.contains_key("sub/b.txt"));
        assert!(!rep.manifest.contains_key("sub/other.txt"));
        assert!(rep.manifest.is_empty());
        assert!(rep.is_uncertain("sub/b.txt"));
        assert!(eng.on_local_scan(rep, 2000).is_empty());
        assert!(eng.tombstones().is_empty());
        assert_eq!(eng.local_entry("sub/b.txt"), Some(&b));
    }

    // ---------- Round 2, #32: remote ops respect the disk ----------

    #[test]
    fn just_edited_file_is_not_silently_deleted() {
        // Agreed v0; the user edits the file on disk WITHOUT a
        // rescan (the scanner runs every 2 s, so this window is
        // real). A remote delete targeting the agreed version must
        // preserve the edit as a conflict file, not plain-delete it
        // — deciding from the stale scanned entry would lose the
        // edit. The untouched file still plain-deletes.
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let g0 = write_file(&root, "g.txt", "g0");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan(
            report([(v0.path.clone(), v0.clone()), (g0.path.clone(), g0.clone())].into()),
            1000,
        );
        assert!(eng
            .on_remote_manifest("peer", vec![v0.clone(), g0.clone()])
            .is_empty());
        write_file(&root, "f.txt", "just-edited, longer");
        match eng.on_remote_delete("f.txt", v0.mtime_ms + 1000, Some(&v0.hash)) {
            DeleteOutcome::ConflictDeleted { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"just-edited, longer"
                );
            }
            other => panic!("expected ConflictDeleted, got {other:?}"),
        }
        assert!(!root.join("f.txt").exists());
        assert_eq!(eng.conflicts, 1);
        assert_eq!(
            eng.on_remote_delete("g.txt", g0.mtime_ms + 1000, Some(&g0.hash)),
            DeleteOutcome::Deleted
        );
        assert!(!root.join("g.txt").exists());
        assert_eq!(eng.conflicts, 1);
    }

    #[test]
    fn just_created_file_is_preserved_as_conflict_on_delete() {
        // The peer had f.txt (v1) and deleted it; we independently
        // created f.txt with different content after our last scan,
        // so the engine has no entry for it. The delete must not
        // silently remove the just-created file: the #4 conflict
        // route applies and the content survives as a conflict file.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        let peer_v1 = entry_for("f.txt", b"peer v1", 1000);
        write_file(&root, "f.txt", "our fresh file");
        match eng.on_remote_delete("f.txt", 2000, Some(&peer_v1.hash)) {
            DeleteOutcome::ConflictDeleted { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"our fresh file"
                );
            }
            other => panic!("expected ConflictDeleted, got {other:?}"),
        }
        assert!(!root.join("f.txt").exists());
        assert_eq!(eng.conflicts, 1);
    }

    #[test]
    fn recreated_file_survives_stale_delete() {
        // Agree v1; delete locally (tombstone); recreate with
        // different content; the peer's delete for v1 is stale for
        // the new incarnation: ignored outright, file kept. Once the
        // peer learns the recreated version, the marker clears and a
        // later delete for the old version takes the #4 conflict
        // route instead — the content is still preserved, just under
        // a conflict name.
        let root = tmp_root();
        let v1 = write_file(&root, "f.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        eng.on_local_scan(report([(v1.path.clone(), v1.clone())].into()), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v1.clone()]).is_empty());
        std::fs::remove_file(root.join("f.txt")).unwrap();
        let rep = scan_dir(&root, None).unwrap();
        let changes = eng.on_local_scan(rep, 2000);
        assert!(changes
            .iter()
            .any(|c| matches!(c, LocalChange::Delete { .. })));
        assert!(eng.tombstones().contains_key("f.txt"));
        let v2 = write_file(&root, "f.txt", "v2 recreated, longer");
        let rep = scan_dir(&root, None).unwrap();
        let changes = eng.on_local_scan(rep, 3000);
        assert!(changes
            .iter()
            .any(|c| matches!(c, LocalChange::Upsert(e) if e.path == "f.txt")));
        assert!(!eng.tombstones().contains_key("f.txt"));
        assert_eq!(
            eng.on_remote_delete("f.txt", 4000, Some(&v1.hash)),
            DeleteOutcome::Stale
        );
        assert_eq!(
            std::fs::read(root.join("f.txt")).unwrap(),
            b"v2 recreated, longer"
        );
        assert_eq!(eng.local_entry("f.txt"), Some(&v2));
        assert_eq!(eng.conflicts, 0);
        assert!(eng.on_remote_manifest("peer", vec![v2.clone()]).is_empty());
        match eng.on_remote_delete("f.txt", 5000, Some(&v1.hash)) {
            DeleteOutcome::ConflictDeleted { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"v2 recreated, longer"
                );
            }
            other => panic!("expected ConflictDeleted after peer learned v2, got {other:?}"),
        }
    }

    #[test]
    fn prune_stale_tombstones_marks_recreated() {
        // A file deleted (tombstone recorded) and recreated before a
        // restart: startup pruning clears the tombstone AND marks
        // the path recreated, so a delete for the old version
        // re-sent by the peer is still recognised as stale for the
        // new incarnation.
        let root = tmp_root();
        let v1 = write_file(&root, "f.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.tombstones.insert("f.txt".to_string(), 1000);
        write_file(&root, "f.txt", "v2 recreated, longer");
        assert_eq!(eng.prune_stale_tombstones(), 1);
        assert!(!eng.tombstones().contains_key("f.txt"));
        assert_eq!(
            eng.on_remote_delete("f.txt", 2000, Some(&v1.hash)),
            DeleteOutcome::Stale
        );
        assert_eq!(
            std::fs::read(root.join("f.txt")).unwrap(),
            b"v2 recreated, longer"
        );
    }

    #[test]
    fn identical_recreate_still_deletes() {
        // Same flow as above, but the recreated file is byte-identical
        // to the deleted version: the delete targets exactly what is
        // on disk, so it applies (plain delete, no conflict file) and
        // the two sides converge instead of disagreeing forever.
        let root = tmp_root();
        let v1 = write_file(&root, "f.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(v1.path.clone(), v1.clone())].into()), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v1.clone()]).is_empty());
        std::fs::remove_file(root.join("f.txt")).unwrap();
        let rep = scan_dir(&root, None).unwrap();
        eng.on_local_scan(rep, 2000);
        write_file(&root, "f.txt", "v1");
        let rep = scan_dir(&root, None).unwrap();
        eng.on_local_scan(rep, 3000);
        assert_eq!(
            eng.on_remote_delete("f.txt", 4000, Some(&v1.hash)),
            DeleteOutcome::Deleted
        );
        assert!(!root.join("f.txt").exists());
        assert_eq!(eng.conflicts, 0);
    }

    #[test]
    fn tombstone_only_deletes_the_version_it_targets() {
        // We deleted f.txt (agreed v1, tombstone). The peer's manifest
        // still lists v1 -> DeleteRemote with the target hash. But
        // when the peer's copy is a different version (edited or
        // recreated after our delete), we download it instead of
        // deleting a live file.
        let root = tmp_root();
        let v1 = write_file(&root, "f.txt", "v1");
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report([(v1.path.clone(), v1.clone())].into()), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v1.clone()]).is_empty());
        std::fs::remove_file(root.join("f.txt")).unwrap();
        let rep = scan_dir(&root, None).unwrap();
        eng.on_local_scan(rep, 2000);
        assert!(eng.tombstones().contains_key("f.txt"));
        assert_eq!(
            eng.on_remote_manifest("peer", vec![v1.clone()]),
            vec![RemoteAction::DeleteRemote {
                path: "f.txt".to_string(),
                deleted_ms: 2000,
                target_hash: Some(v1.hash.clone()),
            }]
        );
        let v2 = entry_for("f.txt", b"v2 peer edit", v1.mtime_ms + 5000);
        assert_eq!(
            eng.on_remote_manifest("peer", vec![v2]),
            vec![RemoteAction::Download("f.txt".to_string())]
        );
    }

    #[test]
    fn tombstone_without_target_falls_back_to_mtime() {
        // A tombstone for a never-agreed path has no target hash: the
        // old mtime comparison still decides (back-compat for
        // tombstones recorded before #32, and for deletes from older
        // peers).
        let root = tmp_root();
        let mut eng = FileEngine::new(root);
        eng.tombstones.insert("x.txt".to_string(), 5000);
        let old = entry_for("x.txt", b"old", 4000);
        assert_eq!(
            eng.on_remote_manifest("peer", vec![old]),
            vec![RemoteAction::DeleteRemote {
                path: "x.txt".to_string(),
                deleted_ms: 5000,
                target_hash: None,
            }]
        );
        let new = entry_for("x.txt", b"newer copy here", 6000);
        assert_eq!(
            eng.on_remote_manifest("peer", vec![new]),
            vec![RemoteAction::Download("x.txt".to_string())]
        );
    }

    #[test]
    fn remote_manifest_same_content_as_unscanned_file_downloads_nothing() {
        // We created f.txt after the last scan; the peer's manifest
        // lists the same content. Nothing to download — and a
        // FileMeta for that content is ignored too.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        let ours = write_file(&root, "f.txt", "same content");
        let peer_same = entry_for("f.txt", b"same content", ours.mtime_ms + 1000);
        assert!(eng.on_remote_manifest("peer", vec![peer_same]).is_empty());
        let peer_entry = entry_for("f.txt", b"same content", ours.mtime_ms + 1000);
        assert_eq!(
            eng.on_remote_meta("peer", &peer_entry),
            MetaDecision::Ignore
        );
    }

    #[test]
    fn remote_manifest_does_not_clobber_just_created_file() {
        // No scan since we created f.txt; the peer's manifest lists a
        // different version of the same path. The manifest drives a
        // download — and the commit preserves our just-created file
        // as a conflict file instead of overwriting it.
        let root = tmp_root();
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        write_file(&root, "f.txt", "our fresh file");
        let peer_other = entry_for("f.txt", b"peer's version", 1000);
        assert_eq!(
            eng.on_remote_manifest("peer", vec![peer_other.clone()]),
            vec![RemoteAction::Download("f.txt".to_string())]
        );
        match receive(&mut eng, "peer", &peer_other, b"peer's version") {
            DoneDecision::CommittedWithConflict { conflict_path } => {
                assert_eq!(
                    std::fs::read(root.join(&conflict_path)).unwrap(),
                    b"our fresh file"
                );
            }
            other => panic!("expected CommittedWithConflict, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(root.join("f.txt")).unwrap(),
            b"peer's version"
        );
    }

    #[test]
    fn unreadable_local_file_blocks_remote_delete_and_overwrite() {
        // The local file's parent directory is replaced by a regular
        // file mid-transfer (ENOTDIR on every access — the
        // deterministic stand-in for a locked / permission-denied
        // file, which cannot be produced reliably as root): both a
        // remote overwrite and a remote delete must fail closed,
        // keeping the manifest untouched, instead of deciding on
        // content they cannot read.
        let root = tmp_root();
        let v0 = write_file(&root, "sub/f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        eng.set_device_name("MacBook".to_string());
        let m = scan_dir(&root, None).unwrap().manifest;
        eng.on_local_scan(report(m), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        let v1_content = b"v1 from peer";
        let v1 = entry_for("sub/f.txt", v1_content, v0.mtime_ms + 1000);
        assert_eq!(
            eng.on_remote_meta("peer", &v1),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer", "sub/f.txt", 0, v1_content),
            ChunkDecision::Appended
        );
        std::fs::remove_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub"), b"not a directory").unwrap();
        // Round 2, #42: an unreadable local file is a disk failure
        // (CommitFailed), not a hash failure (Mismatch).
        assert!(matches!(
            eng.on_remote_done("peer", &v1),
            DoneDecision::CommitFailed { .. }
        ));
        assert_eq!(eng.local_entry("sub/f.txt"), Some(&v0));
        assert_eq!(
            eng.on_remote_delete("sub/f.txt", v0.mtime_ms + 2000, Some(&v0.hash)),
            DeleteOutcome::DeleteFailed
        );
        assert_eq!(eng.local_entry("sub/f.txt"), Some(&v0));
    }

    #[test]
    fn corrupt_bytes_are_mismatch_not_commit_failed() {
        // Round 2, #42: the split cuts both ways — bytes that fail
        // the hash check are still Mismatch (checksum), even though
        // a disk failure during the same step is CommitFailed.
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        let m = scan_dir(&root, None).unwrap().manifest;
        eng.on_local_scan(report(m), 1000);
        assert!(eng.on_remote_manifest("peer", vec![v0.clone()]).is_empty());
        let v1 = entry_for("f.txt", b"v1 from peer", v0.mtime_ms + 1000);
        assert_eq!(
            eng.on_remote_meta("peer", &v1),
            MetaDecision::Start { resume_from: 0 }
        );
        // Same length as v1, different bytes: the size check passes,
        // the hash check fails.
        assert_eq!(
            eng.on_remote_chunk("peer", "f.txt", 0, b"v1 corrupted"),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer", &v1), DoneDecision::Mismatch);
        // The local file is untouched.
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), b"v0");
    }

    #[test]
    fn superseded_transfer_is_stale_not_a_failure() {
        // Round 2, #42: a transfer that started for v1, was
        // superseded when v1 was agreed via another peer and the
        // local file then moved on to v2, is dropped as Stale —
        // never logged as a hash or disk failure.
        let root = tmp_root();
        let v0 = write_file(&root, "f.txt", "v0");
        let mut eng = FileEngine::new(root.clone());
        let m = scan_dir(&root, None).unwrap().manifest;
        eng.on_local_scan(report(m), 1000);
        assert!(eng
            .on_remote_manifest("peer-a", vec![v0.clone()])
            .is_empty());
        let v1_content = b"v1 from peer";
        let v1 = entry_for("f.txt", v1_content, v0.mtime_ms + 1000);
        // Peer A starts sending v1; the transfer is in flight.
        assert_eq!(
            eng.on_remote_meta("peer-a", &v1),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer-a", "f.txt", 0, v1_content),
            ChunkDecision::Appended
        );
        // Peer B sends the same v1 and completes it: v1 is agreed
        // and committed.
        assert_eq!(
            eng.on_remote_meta("peer-b", &v1),
            MetaDecision::Start { resume_from: 0 }
        );
        assert_eq!(
            eng.on_remote_chunk("peer-b", "f.txt", 0, v1_content),
            ChunkDecision::Appended
        );
        assert_eq!(eng.on_remote_done("peer-b", &v1), DoneDecision::Committed);
        // The local file moves on to v2.
        write_file(&root, "f.txt", "v2 local edit");
        let m = scan_dir(&root, None).unwrap().manifest;
        eng.on_local_scan(report(m), 2000);
        // Peer A's FileDone for the now-superseded v1: dropped as
        // stale, and the local v2 is untouched.
        assert_eq!(eng.on_remote_done("peer-a", &v1), DoneDecision::Stale);
        assert_eq!(std::fs::read(root.join("f.txt")).unwrap(), b"v2 local edit");
    }

    #[test]
    fn incremental_scan_matches_full_scan() {
        // Round 2, #43: edits, deletes, adds, and a rename, all
        // delivered as events — the incremental manifest is
        // identical to a fresh full scan, and the engine diffs it
        // the same way.
        let root = tmp_root();
        write_file(&root, "a.txt", "aaa");
        write_file(&root, "sub/b.txt", "bbb");
        write_file(&root, "sub/c.txt", "ccc");
        write_file(&root, "gone.txt", "gone");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report(m1.clone()), 1000);

        write_file(&root, "a.txt", "aaa edited");
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        write_file(&root, "new.txt", "new");
        std::fs::rename(root.join("sub/b.txt"), root.join("sub/b2.txt")).unwrap();
        write_file(&root, "sub/c.txt", "ccc edited");

        let changed = vec![
            "a.txt".to_string(),
            "gone.txt".to_string(),
            "new.txt".to_string(),
            "sub/b.txt".to_string(),
            "sub/b2.txt".to_string(),
            "sub/c.txt".to_string(),
        ];
        let inc = scan_changed(&root, &m1, &changed).unwrap();
        let full = scan_dir(&root, Some(&m1)).unwrap();
        assert_eq!(inc.manifest, full.manifest);
        assert!(inc.skipped.is_empty());
        let changes = eng.on_local_scan(inc, 2000);
        let got: std::collections::HashSet<String> = changes
            .iter()
            .map(|c| match c {
                LocalChange::Upsert(e) => format!("upsert {}", e.path),
                LocalChange::Delete { path, .. } => format!("delete {path}"),
            })
            .collect();
        assert_eq!(
            got,
            [
                "upsert a.txt",
                "upsert new.txt",
                "upsert sub/b2.txt",
                "upsert sub/c.txt",
                "delete gone.txt",
                "delete sub/b.txt",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect()
        );
    }

    #[test]
    fn incremental_scan_catches_same_size_same_mtime_edit() {
        // Round 2, #43: the (size, mtime) cache misses an edit that
        // keeps both — the event-driven path re-hashes on the event,
        // and the forced-rehash full scan catches it when the event
        // was lost.
        let root = tmp_root();
        let e1 = write_file(&root, "f.txt", "abcd");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        // Same length, different bytes, mtime restored to the original.
        write_file(&root, "f.txt", "wxyz");
        set_mtime(&root.join("f.txt"), e1.mtime_ms);
        // The cached full scan misses it (size + mtime unchanged).
        let cached = scan_dir(&root, Some(&m1)).unwrap().manifest;
        assert_eq!(cached.get("f.txt").unwrap().hash, e1.hash);
        // The incremental path re-hashes on the event: caught.
        let inc = scan_changed(&root, &m1, &["f.txt".to_string()]).unwrap();
        assert_ne!(inc.manifest.get("f.txt").unwrap().hash, e1.hash);
        // So does the forced-rehash full scan (the safety net for a
        // lost event).
        let forced = scan_dir_with(&root, Some(&m1), true).unwrap().manifest;
        assert_ne!(forced.get("f.txt").unwrap().hash, e1.hash);
        assert_eq!(inc.manifest, forced);
    }

    #[test]
    fn incremental_scan_batch_rename_converges() {
        // Round 2, #43: five renames at once (one across
        // directories) converge — every old path is a confirmed
        // delete, every new path an upsert, and the manifest equals
        // a fresh full scan.
        let root = tmp_root();
        for i in 0..5 {
            write_file(&root, &format!("dir/f{i}.txt"), &format!("content {i}"));
        }
        write_file(&root, "other.txt", "other");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report(m1.clone()), 1000);

        let mut changed = Vec::new();
        for i in 0..5 {
            let old = format!("dir/f{i}.txt");
            let new = if i == 4 {
                "moved.txt".to_string()
            } else {
                format!("dir/g{i}.txt")
            };
            std::fs::rename(root.join(&old), root.join(&new)).unwrap();
            changed.push(old);
            changed.push(new);
        }
        let inc = scan_changed(&root, &m1, &changed).unwrap();
        let full = scan_dir(&root, Some(&m1)).unwrap();
        assert_eq!(inc.manifest, full.manifest);
        let changes = eng.on_local_scan(inc, 2000);
        assert_eq!(changes.len(), 10);
        assert_eq!(
            changes
                .iter()
                .filter(|c| matches!(c, LocalChange::Delete { .. }))
                .count(),
            5
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| matches!(c, LocalChange::Upsert(_)))
                .count(),
            5
        );
    }

    #[test]
    fn lost_events_reconverge_on_full_scan() {
        // Round 2, #43: no events delivered, nothing detected — and
        // the next full scan (the periodic reconciliation) picks
        // everything up. A lost event delays a change, it never
        // loses it.
        let root = tmp_root();
        write_file(&root, "a.txt", "aaa");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report(m1.clone()), 1000);

        write_file(&root, "a.txt", "aaa edited");
        write_file(&root, "b.txt", "bbb");
        let inc = scan_changed(&root, &m1, &[]).unwrap();
        assert_eq!(inc.manifest, m1);
        assert!(eng.on_local_scan(inc, 2000).is_empty());

        let full = scan_dir(&root, Some(&m1)).unwrap();
        let changes = eng.on_local_scan(full, 3000);
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn incremental_scan_directory_delete_and_recovery() {
        // Round 2, #43: deleting a whole directory tombstones its
        // files from one directory event, and recreating it brings
        // them back from one directory event.
        let root = tmp_root();
        write_file(&root, "sub/a.txt", "a");
        write_file(&root, "sub/b.txt", "b");
        write_file(&root, "top.txt", "top");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report(m1.clone()), 1000);

        std::fs::remove_dir_all(root.join("sub")).unwrap();
        let inc = scan_changed(&root, &m1, &["sub".to_string()]).unwrap();
        assert!(!inc.manifest.contains_key("sub/a.txt"));
        assert!(!inc.manifest.contains_key("sub/b.txt"));
        assert!(inc.manifest.contains_key("top.txt"));
        let changes = eng.on_local_scan(inc, 2000);
        assert_eq!(changes.len(), 2);
        assert!(eng.tombstones().contains_key("sub/a.txt"));
        assert!(eng.tombstones().contains_key("sub/b.txt"));

        write_file(&root, "sub/a.txt", "a");
        write_file(&root, "sub/b.txt", "b");
        let m2: BTreeMap<String, FileEntry> = eng
            .local_manifest()
            .into_iter()
            .map(|e| (e.path.clone(), e))
            .collect();
        let inc = scan_changed(&root, &m2, &["sub".to_string()]).unwrap();
        assert!(inc.manifest.contains_key("sub/a.txt"));
        assert!(inc.manifest.contains_key("sub/b.txt"));
        let changes = eng.on_local_scan(inc, 3000);
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().all(|c| matches!(c, LocalChange::Upsert(_))));
    }

    #[test]
    fn incremental_scan_directory_event_covers_children() {
        // Round 2, #43: one event for a directory re-scans the
        // whole subtree — a new file inside it is found without its
        // own event.
        let root = tmp_root();
        write_file(&root, "sub/a.txt", "a");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        write_file(&root, "sub/b.txt", "b");
        let inc = scan_changed(&root, &m1, &["sub".to_string()]).unwrap();
        assert!(inc.manifest.contains_key("sub/b.txt"));
        let full = scan_dir(&root, Some(&m1)).unwrap();
        assert_eq!(inc.manifest, full.manifest);
    }

    #[test]
    fn incremental_scan_never_tombstones_unreadable() {
        // Round 2, #31 applies to the incremental path too: a file
        // whose parent became unreadable (here: replaced by a
        // regular file, ENOTDIR on every access — the deterministic
        // stand-in for a locked / permission-denied file, which
        // cannot be produced reliably as root) keeps its last valid
        // entry.
        let root = tmp_root();
        let e = write_file(&root, "sub/f.txt", "v0");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let mut eng = FileEngine::new(root.clone());
        eng.on_local_scan(report(m1.clone()), 1000);

        std::fs::remove_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub"), b"not a directory").unwrap();
        let inc = scan_changed(&root, &m1, &["sub/f.txt".to_string()]).unwrap();
        assert_eq!(inc.manifest.get("sub/f.txt"), Some(&e));
        assert!(inc.uncertain.contains("sub/f.txt"));
        assert!(eng.on_local_scan(inc, 2000).is_empty());
        assert!(eng.tombstones().get("sub/f.txt").is_none());
    }

    #[test]
    fn incremental_scan_ignores_invalid_and_ignored_paths() {
        // Paths that cannot be in the manifest (escaping the root,
        // ignored names, the temp dir) are skipped, never treated
        // as deletions — and an unchanged file re-hashes to the same
        // entry.
        let root = tmp_root();
        write_file(&root, "a.txt", "a");
        let m1 = scan_dir(&root, None).unwrap().manifest;
        let inc = scan_changed(
            &root,
            &m1,
            &[
                "../escape.txt".to_string(),
                ".DS_Store".to_string(),
                ".macwinsync-tmp/x.part".to_string(),
                "a.txt".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(inc.manifest, m1);
    }
}
