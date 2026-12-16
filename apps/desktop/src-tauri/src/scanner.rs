//! The file scanner thread: filesystem events drive an incremental
//! scan, and a periodic full scan re-converges anything a lost
//! event hid; every 60 s it re-sends the manifest so missed
//! transfers and deletes converge.
//!
//! Round 2, #43: the scanner used to walk the whole tree every 2 s,
//! so the cost of a tick grew with the file count even when nothing
//! changed. Now a `notify` watcher (inotify / FSEvents /
//! ReadDirectoryChanges) reports changed paths, and the tick
//! re-scans only those (`scan_changed` — a same-size edit that kept
//! its mtime is re-hashed, because the event, not the mtime, is the
//! evidence of change). The full scan is still the safety net, on
//! three triggers: every 60 s (the manifest cycle), after a wake
//! (events may have been missed while asleep), and whenever the
//! watcher is unavailable (its old behaviour — a full scan every
//! tick). Every 10th full scan re-hashes everything
//! (`force_rehash`), which catches a same-size/same-mtime edit
//! whose event was lost. A burst of more than 200 changed paths
//! falls back to a full scan instead of 200 subtree walks.

use crate::logger::lock_or_recover;
use crate::sender::send_file_to_peer;
use crate::state::AppState;
use macwinsync_core::filesync::{
    is_ignored, scan_changed, scan_dir_with, LocalChange, ResumeEntry,
};
use macwinsync_core::protocol::{Envelope, FileEntry};
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Full-scan (reconciliation) interval: the manifest cycle.
const FULL_SCAN_MS: u64 = 60_000;
/// Forced-rehash interval: how often a full scan re-hashes every
/// file instead of trusting the (size, mtime) cache (Round 2, #43).
const REHASH_MS: u64 = 600_000;
/// An event burst larger than this falls back to a full scan.
const MAX_INCREMENTAL_PATHS: usize = 200;
/// How often a failed watcher creation is retried (the sync folder
/// may not exist yet).
const WATCHER_RETRY_MS: u64 = 60_000;

/// Start watching `root` recursively, delivering events on `tx`.
/// None when the watcher cannot be created or the root cannot be
/// watched (the caller falls back to periodic full scans).
fn start_watcher(
    root: &std::path::Path,
    tx: mpsc::Sender<notify::Result<Event>>,
) -> Option<RecommendedWatcher> {
    let mut watcher = RecommendedWatcher::new(tx, Config::default()).ok()?;
    watcher.watch(root, RecursiveMode::Recursive).ok()?;
    Some(watcher)
}

/// The changed rel paths in one watcher event, relative to `root`
/// (or its canonical spelling — the OS may report either).
/// Access events are not changes: the scanner's own hashing reads
/// would re-trigger the scan forever. Ignored paths (the temp dir,
/// `.DS_Store`, …) never wake the loop either.
fn event_paths(root: &std::path::Path, canon: &std::path::Path, event: &Event) -> Vec<String> {
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return Vec::new();
    }
    event
        .paths
        .iter()
        .filter_map(|p| p.strip_prefix(root).or_else(|_| p.strip_prefix(canon)).ok())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .filter(|rel| !rel.is_empty() && !is_ignored(rel))
        .collect()
}

/// File scanner thread (v0.2, incremental since Round 2 #43): a
/// filesystem watcher drives incremental scans of changed paths;
/// a full scan reconciles every 60 s (and after a wake, and whenever
/// the watcher is unavailable); every 10th full scan re-hashes
/// everything. A file whose mtime is under 1 s old is still being
/// written — it is left for the next scan. Tombstones are persisted
/// whenever they change.
pub(crate) fn spawn_file_scanner(state: Arc<AppState>) {
    std::thread::spawn(move || {
        let mut last_manifest: BTreeMap<String, FileEntry> = BTreeMap::new();
        let mut last_manifest_sent = 0u64;
        let mut last_tombstones: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        // Last persisted resume index (Round 2, #38): the baseline
        // is re-saved when the tombstones or the resume index
        // changes, so a restart resumes from a checkpoint at most
        // one scan tick (~2 s) old.
        let mut last_resume: Vec<ResumeEntry> = Vec::new();
        // Sync-folder generation (Round 2, #38): the scanner's
        // caches belong to one folder — a switch invalidates them.
        let mut last_gen = state.sync_root_gen.load(Ordering::SeqCst);
        // Last full scan / forced rehash, ms (Round 2, #43). Both
        // start at 0, so the first tick scans fully.
        let mut last_full_scan = 0u64;
        let mut last_rehash = 0u64;
        // Set while paused with events pending: the first tick
        // after resume scans fully, because the paused ticks
        // drained (and dropped) their events.
        let mut needs_full_scan = false;
        // The filesystem watcher (Round 2, #43). Owned by this
        // thread: dropping it (a root switch, or a dead channel)
        // stops watching the old folder. None while the root
        // cannot be watched — the loop then falls back to full
        // scans every tick, the pre-#43 behaviour.
        let (ev_tx, ev_rx) = mpsc::channel::<notify::Result<Event>>();
        let mut watcher: Option<RecommendedWatcher> = None;
        let mut watcher_canon: std::path::PathBuf = std::path::PathBuf::new();
        let mut last_watcher_try = 0u64;
        loop {
            // Phase 1, #1: a wake sets `scan_now`, so the scan runs
            // immediately instead of waiting out the 2 s tick — and
            // forces a manifest send below, so the peer learns what
            // changed while we slept without waiting 60 s.
            let wake_scan = state.scan_now.swap(false, Ordering::SeqCst);
            let now = macwinsync_core::now_ms();
            // Root switch (Round 2, #38): the cached manifest is the
            // old folder's hash-reuse baseline (re-hashing is
            // required, not optional — the new folder's files are
            // different files), the tombstone/resume snapshots are
            // the old folder's, and the manifest must go out
            // immediately so the peer learns the new folder instead
            // of waiting out the 60 s cycle.
            let gen = state.sync_root_gen.load(Ordering::SeqCst);
            if gen != last_gen {
                last_gen = gen;
                last_manifest = BTreeMap::new();
                last_manifest_sent = 0;
                last_tombstones = std::collections::HashMap::new();
                last_resume = Vec::new();
                // Drop the watcher: it watches the old folder. A
                // new one is created below for the new root, and
                // the new folder gets a full scan, not an
                // incremental one against the old manifest.
                watcher = None;
                last_full_scan = 0;
                needs_full_scan = true;
            }
            let root =
                lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
            // (Re)create the watcher when missing, throttled: a
            // root that does not exist yet must not spam the log
            // every 2 s.
            if watcher.is_none() && now.saturating_sub(last_watcher_try) >= WATCHER_RETRY_MS {
                last_watcher_try = now;
                match start_watcher(&root, ev_tx.clone()) {
                    Some(w) => {
                        watcher_canon =
                            std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
                        watcher = Some(w);
                    }
                    None => {
                        state.push_log(
                            "warn",
                            format!(
                                "file watcher unavailable for {}: falling back to periodic full scans",
                                root.display()
                            ),
                        );
                    }
                }
            }
            // Wait for filesystem events (or the 2 s tick, or a
            // wake). A burst is drained at once, so one editor save
            // (create + several modifies) scans once, not once per
            // event.
            let mut changed: Vec<String> = Vec::new();
            if !wake_scan {
                match ev_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(Ok(ev)) => {
                        changed.extend(event_paths(&root, &watcher_canon, &ev));
                        while let Ok(Ok(ev)) = ev_rx.try_recv() {
                            changed.extend(event_paths(&root, &watcher_canon, &ev));
                        }
                    }
                    Ok(Err(e)) => {
                        state.push_log("warn", format!("file watcher error: {e}"));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // The watcher is gone; recreate it next tick.
                        watcher = None;
                    }
                }
            }
            if state.pauses().files_paused() {
                // While paused, events are drained above and dropped
                // — the first tick after resume scans fully instead.
                if !changed.is_empty() {
                    needs_full_scan = true;
                }
                continue;
            }
            let now = macwinsync_core::now_ms();
            // Which scan? A wake, a resume after pause, a missing
            // watcher, or the 60 s reconciliation cycle all take a
            // full scan; a small event batch takes the incremental
            // path; a huge burst falls back to a full scan; an empty
            // tick with nothing due scans nothing at all.
            let full_due = wake_scan
                || needs_full_scan
                || watcher.is_none()
                || now.saturating_sub(last_full_scan) >= FULL_SCAN_MS;
            let rehash_due = now.saturating_sub(last_rehash) >= REHASH_MS;
            let report = if full_due {
                let r = scan_dir_with(&root, Some(&last_manifest), rehash_due);
                last_full_scan = now;
                if rehash_due {
                    last_rehash = now;
                }
                needs_full_scan = false;
                r
            } else if !changed.is_empty() {
                if changed.len() > MAX_INCREMENTAL_PATHS {
                    last_full_scan = now;
                    scan_dir_with(&root, Some(&last_manifest), false)
                } else {
                    scan_changed(&root, &last_manifest, &changed)
                }
            } else {
                continue;
            };
            let mut report = match report {
                Ok(m) => m,
                Err(e) => {
                    state.push_log("warn", format!("file scan failed: {e}"));
                    continue;
                }
            };
            for s in &report.skipped {
                state.push_log("info", format!("skipped file {} ({})", s.path, s.reason));
            }
            if report.incomplete {
                state.push_log(
                    "warn",
                    "file scan incomplete: some files or directories could not be read; keeping last valid manifest for them, no deletes issued for unreadable paths".to_string(),
                );
            }
            // A file whose mtime is under 1 s old is still being
            // written. Hide its change from the engine this round
            // (keep the old entry) so the next scan re-detects it
            // once settled — feeding it now would send a stale hash
            // and the receiver would reject the transfer.
            let old_local: BTreeMap<String, FileEntry> = state
                .file_engine
                .lock()
                .unwrap()
                .local_manifest()
                .into_iter()
                .map(|e| (e.path.clone(), e))
                .collect();
            // The raw manifest stays the hash-reuse baseline for the
            // next scan; only the engine gets the settled view.
            let manifest = std::mem::take(&mut report.manifest);
            let mut filtered = manifest.clone();
            for (path, entry) in &manifest {
                if old_local.get(path) != Some(entry) && now.saturating_sub(entry.mtime_ms) < 1000 {
                    match old_local.get(path) {
                        Some(old) => {
                            filtered.insert(path.clone(), old.clone());
                        }
                        None => {
                            filtered.remove(path);
                        }
                    }
                }
            }
            report.manifest = filtered;
            let changes = state.file_engine.lock().unwrap().on_local_scan(report, now);
            last_manifest = manifest;
            let paired = state.store.load_paired().unwrap_or_default();
            for change in changes {
                match change {
                    LocalChange::Upsert(entry) => {
                        for peer in &paired {
                            send_file_to_peer(&state, &peer.id, &entry, None);
                        }
                    }
                    LocalChange::Delete {
                        path,
                        deleted_ms,
                        target_hash,
                    } => {
                        for peer in &paired {
                            state.send_file_envelope(
                                &peer.id,
                                Envelope::file_delete_with_target(
                                    &state.identity.id,
                                    state.next_file_seq(),
                                    now,
                                    &path,
                                    deleted_ms,
                                    target_hash.as_deref(),
                                ),
                            );
                        }
                        state.push_log("info", format!("deleted file {path}"));
                    }
                }
            }
            // Persist the baseline when it changed (Round 2, #38):
            // tombstones and the resume index, snapshotted together
            // so a restart never sees a tombstone without its
            // matching resume entry or vice versa. Saving only on
            // change keeps this to one small atomic write per scan
            // tick at most, even mid-transfer.
            let (tombs, resume) = {
                let eng = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger);
                (eng.tombstones().clone(), eng.resume_entries())
            };
            if tombs != last_tombstones || resume != last_resume {
                let snap = lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                    .snapshot();
                if state.store.save_filesync_state(&root, &snap).is_ok() {
                    last_tombstones = tombs;
                    last_resume = resume;
                }
            }
            // Convergence: re-send the manifest every 60 s — or
            // immediately after a wake (Phase 1, #1).
            if now - last_manifest_sent >= 60_000 || wake_scan {
                last_manifest_sent = now;
                for peer in &paired {
                    state.send_manifest_to(&peer.id);
                }
            }
        }
    });
}
