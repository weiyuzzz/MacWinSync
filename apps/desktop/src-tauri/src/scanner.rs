//! The file scanner thread: every 2 s it scans the sync folder and
//! pushes local changes to every paired peer; every 60 s it re-sends
//! the manifest so missed transfers and deletes converge.

use crate::logger::lock_or_recover;
use crate::sender::send_file_to_peer;
use crate::state::AppState;
use macwinsync_core::filesync::{scan_dir, LocalChange, ResumeEntry};
use macwinsync_core::protocol::{Envelope, FileEntry};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// File scanner thread (v0.2): every 2 s, scan the sync folder and
/// push local changes to every paired peer; every 60 s, re-send the
/// manifest to every paired peer so missed transfers and deletes
/// converge. A file whose mtime is under 1 s old is still being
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
        loop {
            // Phase 1, #1: a wake sets `scan_now`, so the scan runs
            // immediately instead of waiting out the 2 s tick — and
            // forces a manifest send below, so the peer learns what
            // changed while we slept without waiting 60 s.
            let wake_scan = state.scan_now.swap(false, Ordering::SeqCst);
            if !wake_scan {
                std::thread::sleep(Duration::from_secs(2));
            }
            if state.is_paused() {
                continue;
            }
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
            }
            let root =
                lock_or_recover(&state.sync_folder, "sync_folder", &state.file_logger).clone();
            let mut report = match scan_dir(&root, Some(&last_manifest)) {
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
