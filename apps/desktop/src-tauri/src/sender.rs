//! The sender worker: one shared TLS connection per paired peer,
//! per-peer priority (clipboard) and bulk (file) outbox queues, the
//! heartbeat Ping schedule, and the per-peer dialer threads
//! (Issue #12). File envelopes go out through here too
//! (`send_file_to_peer`).

use crate::consts::BULK_BUSY_WAIT;
use crate::consts::BULK_CAP;
use crate::consts::CLIPBOARD_WAIT_WARN_MS;
use crate::consts::IDLE_WAIT;
use crate::consts::MAX_TASKS_PER_PEER;
use crate::consts::OUTBOX_CAP;
use crate::dial::connect_and_register;
use crate::dial::DialOutcome;
use crate::logger::lock_or_recover;
use crate::state::AppState;
use crate::state::ReadWrite;
use crate::util::short_id;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use macwinsync_core::backoff::ReconnectBackoff;
use macwinsync_core::filesync::read_chunk_sized;
use macwinsync_core::protocol::{
    chunk_bytes_for, envelope_frame_bytes, write_timeout_for, Envelope, FileEntry, MessageType,
    HEARTBEAT_INTERVAL_MS, MAX_MISSED_HEARTBEATS,
};
use macwinsync_core::transport::send_envelope;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// Write one envelope to a locked connection with a per-envelope
/// adaptive write timeout (Phase 2, #9), and report the frame size
/// and write duration so the caller can feed its per-peer bandwidth
/// measurement. The timeout scales with the frame size and the
/// peer's measured bandwidth (`protocol::write_timeout_for`): a
/// small frame keeps the 1500 ms floor, a 64 KiB chunk on a slow
/// link gets up to 30 s, and a dead peer still cannot hold the
/// connection lock longer than that. The timeout is set on the
/// socket under the same connection lock that guards the write, so
/// no other writer can interleave a different timeout in between.
/// Returns the send result, the frame's estimated byte size, and
/// how long the write took.
pub(crate) fn send_envelope_timed(
    stream: &mut Box<dyn ReadWrite + Send>,
    env: &Envelope,
    measured_bps: Option<u64>,
) -> (macwinsync_core::Result<()>, usize, Duration) {
    let frame_bytes = envelope_frame_bytes(env);
    let timeout = write_timeout_for(frame_bytes, measured_bps);
    let _ = stream.set_write_timeout(Some(timeout));
    let started = std::time::Instant::now();
    let result = send_envelope(stream, env);
    (result, frame_bytes, started.elapsed())
}

/// A request to queue (or reconcile) one outbound file transfer
/// (Round 2, #36). Producers are the file scanner (a local change)
/// and the reader threads (a peer's FileRequest); the sender worker
/// owns the queues and merges requests into them (see
/// `merge_transfer_task`).
#[derive(Debug, Clone)]
pub(crate) struct FileTransferRequest {
    pub peer_id: String,
    pub entry: FileEntry,
    /// Some(offset) when the peer asked for this file and already
    /// holds that many bytes (FileRequest): the receiver's offset is
    /// authoritative, and the task rewinds to it. None for a local
    /// push (scanner Upsert): an existing task for the same version
    /// is left alone.
    pub resume_from: Option<u64>,
}

/// Worker-side state for one outbound transfer (Round 2, #36): the
/// file's metadata, the next byte offset to send, and whether its
/// FileMeta already went out. The worker reads chunks from disk as
/// it sends them instead of queueing one envelope per chunk up
/// front — a 256 MiB file is one small task, not ~4100 envelopes,
/// so the bulk queue can never drop a chunk mid-stream and memory
/// stays bounded however large the file or the directory is. On a
/// connection failure the task stays at the head with its offset;
/// the receiver re-requests from what it holds and the task rewinds
/// to that offset (see `merge_transfer_task`).
#[derive(Debug, Clone)]
struct FileTransferTask {
    entry: FileEntry,
    next_offset: u64,
    meta_sent: bool,
}

/// What `merge_transfer_task` did with a request (Round 2, #36).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeOutcome {
    /// A new task was queued (the caller counts it in `outbox_depth`).
    Queued,
    /// The request only reconciled a task already queued for the
    /// same file (rewind or replace) — no new queue entry.
    Reconciled,
    /// No task was queued: the per-peer queue is at its cap. The
    /// file is re-driven by the manifest cycle.
    DroppedAtCap,
}

/// Merge one transfer request into a peer's task queue (Round 2,
/// #36).
///
/// - Same path + same version (hash + size): a FileRequest rewinds
///   the task to the receiver's offset and clears `meta_sent`, so
///   the FileMeta is re-sent and the receiver re-validates before
///   taking chunks; a local push leaves the task alone.
/// - Same path, different version: the task is replaced — the old
///   version is no longer worth sending.
/// - New path: queued, unless the per-peer cap is hit — then the
///   request is dropped (the peer re-requests the file on the next
///   manifest exchange; the scanner's push is re-driven the same
///   way).
fn merge_transfer_task(
    queue: &mut VecDeque<FileTransferTask>,
    req: FileTransferRequest,
    cap: usize,
) -> MergeOutcome {
    if let Some(existing) = queue.iter_mut().find(|t| t.entry.path == req.entry.path) {
        if existing.entry.hash == req.entry.hash && existing.entry.size == req.entry.size {
            if let Some(off) = req.resume_from {
                existing.next_offset = off.min(existing.entry.size);
                existing.meta_sent = false;
            }
        } else {
            *existing = FileTransferTask {
                entry: req.entry,
                next_offset: req.resume_from.unwrap_or(0),
                meta_sent: false,
            };
        }
        return MergeOutcome::Reconciled;
    }
    if queue.len() >= cap {
        return MergeOutcome::DroppedAtCap;
    }
    queue.push_back(FileTransferTask {
        entry: req.entry,
        next_offset: req.resume_from.unwrap_or(0),
        meta_sent: false,
    });
    MergeOutcome::Queued
}

/// True when the peer's bulk queue still holds a FileDelete for this
/// path (Round 2, #36): the file was deleted locally after its
/// transfer task started. The task must stop — no FileDone, so the
/// receiver never commits the stale bytes — instead of racing the
/// delete. The delete drains first (bulk runs before tasks each
/// tick), and the next manifest cycle re-drives whatever is left.
fn bulk_has_delete_for(
    bulk: &HashMap<String, VecDeque<Envelope>>,
    peer_id: &str,
    path: &str,
) -> bool {
    bulk.get(peer_id)
        .map(|q| {
            q.iter()
                .any(|e| e.msg_type == MessageType::FileDelete && e.path.as_deref() == Some(path))
        })
        .unwrap_or(false)
}

/// Sender worker (finding 3 / NEW-3): one shared TLS connection per
/// paired peer, `hello` on a fresh connect, and **per-peer** outbox
/// queues retried independently. A stuck or offline peer stalls only
/// its own queue — it can no longer wedge the whole worker
/// (head-of-line blocking) or block delivery to healthy peers, and a
/// retry never re-sends to peers that already received it.
///
/// Two queues per peer (v0.2): priority (clipboard) drains first and
/// fully, bulk (file envelopes) drains up to 256 KiB per tick — a big
/// file transfer can never starve a clipboard paste behind it.
///
/// Since Round 2, #36 the bulk queue holds only file *control*
/// envelopes (manifest pages, deletes, requests). File data travels
/// as transfer tasks (`tasks`, one per file, worked on demand within
/// the same per-tick budget): the queue can no longer drop a chunk
/// mid-stream, and a file's bytes are read from disk as they are
/// sent instead of being queued up front.
///
/// The connection lives in the shared map (`state.conns`), so the
/// sender writes on the same stream the reader thread reads from —
/// one connection carries traffic both ways.
pub(crate) fn spawn_sender_worker(
    state: Arc<AppState>,
    rx: std::sync::mpsc::Receiver<Envelope>,
    file_rx: std::sync::mpsc::Receiver<(String, Envelope)>,
    task_rx: std::sync::mpsc::Receiver<FileTransferRequest>,
) {
    std::thread::spawn(move || {
        // (Instant, Envelope): the Instant is when the envelope
        // reached this worker, so the clipboard queue wait is
        // measurable (Round 2, #36) — see `note_clipboard_wait`.
        let mut prio: HashMap<String, VecDeque<(std::time::Instant, Envelope)>> = HashMap::new();
        let mut bulk: HashMap<String, VecDeque<Envelope>> = HashMap::new();
        // Outbound file-transfer tasks per peer (Round 2, #36).
        let mut tasks: HashMap<String, VecDeque<FileTransferTask>> = HashMap::new();
        // Per-peer exponential backoff (Phase 1, #8): consecutive
        // failures and the earliest ms at which the next attempt to
        // that peer may run. Recorded at attempt END (NEW-3):
        // recording it at attempt start let a black-hole peer (10 s
        // stall per attempt) retry immediately and monopolise the
        // single worker thread, starving healthy peers. One state
        // per peer — a global backoff would let one dead peer delay
        // redials to every other peer. A wake / network change
        // clears the whole map (see `reset_backoff` below).
        let mut backoffs: HashMap<String, ReconnectBackoff> = HashMap::new();
        // ms of the last heartbeat Ping sent per peer (B4).
        let mut last_ping_ms: HashMap<String, u64> = HashMap::new();
        // Next heartbeat Ping seq per peer (Phase 1, #6): 1-based,
        // monotonic across reconnects. The peer echoes it in its
        // Pong, so the sender can tell which Pings are unanswered.
        let mut ping_seq: HashMap<String, u64> = HashMap::new();
        // Peers already warned about for dropped file envelopes (A1):
        // log once per peer, not once per envelope.
        let mut bulk_drop_warned: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Peers already warned about for a dropped transfer task
        // (Round 2, #36): same warn-once pattern — a task dropped at
        // the per-peer cap is re-driven by the manifest cycle.
        let mut task_drop_warned: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Per-peer dial results (Issue #12): dialer threads report
        // back here; the worker never blocks on a dial.
        let (dial_tx, dial_rx) = std::sync::mpsc::channel::<(String, DialOutcome)>();
        // Hash of the clipboard envelope persisted as the pending
        // item (Phase 3, #11), if any. Cleared once no peer outbox
        // still holds it — delivered, dropped, or pruned with an
        // unpaired peer — so a later restart does not re-send a
        // copy every peer already has.
        let mut persisted_clipboard: Option<String> = None;
        // Peers with a dial in flight — the worker skips them until
        // the dialer thread reports back. Worker-local: only this
        // thread touches it, so no lock is involved.
        let mut dial_in_flight: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Set when the previous iteration pushed file bytes, so the next
        // one does not wait out `IDLE_WAIT` before draining again.
        let mut bulk_pending = false;
        // Set when the previous iteration could not take the connection
        // mutex because the reader thread held it: retry quickly instead
        // of sleeping a full `IDLE_WAIT` with a clipboard paste queued.
        let mut conn_busy = false;
        // ms of the last unpaired-peer prune. The prune also runs on
        // the tick path (below), throttled to once a second, so a
        // removed device's queues are cleaned even when no new
        // envelope arrives afterwards.
        let mut last_prune_ms: u64 = 0;
        // Sync-folder generation (Round 2, #38): a change means the
        // old folder's queued file work must be dropped, never sent
        // into the new folder.
        let mut last_gen = state.sync_root_gen.load(Ordering::SeqCst);
        loop {
            // Root switch (Round 2, #38): the old folder's queued
            // file tasks and control envelopes must never touch the
            // new folder — the scanner re-drives the new folder's
            // files from its manifest, and the peer re-requests what
            // it still needs. The clipboard queue is untouched: a
            // paste is not folder content. The awaiting-save set dies
            // with the tasks — a FileAck for an old-folder file can
            // never arrive for a task that no longer exists.
            let gen = state.sync_root_gen.load(Ordering::SeqCst);
            if gen != last_gen {
                last_gen = gen;
                let dropped_tasks: usize = tasks.values().map(|q| q.len()).sum();
                let dropped_bulk: usize = bulk.values().map(|q| q.len()).sum();
                let dropped = dropped_tasks + dropped_bulk;
                tasks.clear();
                bulk.clear();
                if dropped > 0 {
                    // Saturating: the counter also covers the prio
                    // queue, so it can only drift low, never below
                    // the dropped count — but a wrap would be worse
                    // than a stale count.
                    let _ =
                        state
                            .outbox_depth
                            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                                Some(v.saturating_sub(dropped))
                            });
                    state.push_log(
                        "info",
                        format!(
                            "sync folder changed: dropped {dropped_tasks} queued file task(s) and {dropped_bulk} queued file envelope(s) for the old folder"
                        ),
                    );
                }
                state.prune_files_awaiting_save(&std::collections::HashSet::new());
            }
            let wait = if bulk_pending || conn_busy {
                BULK_BUSY_WAIT
            } else {
                IDLE_WAIT
            };
            conn_busy = false;
            let mut prune_now = false;
            match rx.recv_timeout(wait) {
                Ok(env) => {
                    // Queue the envelope for every paired peer, even one
                    // not discovered yet — it gets it when it appears.
                    // The queue Instant is when the envelope reached
                    // this worker (Round 2, #36): the clipboard queue
                    // wait is measured from here to the send.
                    let queued_at = std::time::Instant::now();
                    let paired = state.store.load_paired().unwrap_or_default();
                    let is_clipboard = matches!(
                        env.msg_type,
                        MessageType::ClipboardText | MessageType::ClipboardImage
                    );
                    for peer in &paired {
                        let q = prio.entry(peer.id.clone()).or_default();
                        if q.len() >= OUTBOX_CAP {
                            // Drop the oldest; net outbox depth unchanged.
                            // Phase 3, #11: a dropped clipboard envelope
                            // is a lost user copy — count it and say so
                            // in the log + status window instead of
                            // dropping it silently. Pings share this
                            // queue, so only clipboard envelopes count.
                            if let Some(old) = q.pop_front() {
                                if matches!(
                                    old.1.msg_type,
                                    MessageType::ClipboardText | MessageType::ClipboardImage
                                ) {
                                    let total = state
                                        .clipboard_dropped_total
                                        .fetch_add(1, Ordering::SeqCst)
                                        + 1;
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "clipboard outbox full for peer {}: dropped oldest queued clipboard item (outbox holds {} per peer, {} dropped since start)",
                                            short_id(&peer.id),
                                            OUTBOX_CAP,
                                            total
                                        ),
                                    );
                                }
                            }
                        } else {
                            state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                        }
                        q.push_back((queued_at, env.clone()));
                    }
                    // Phase 3, #11: persist the latest queued
                    // clipboard envelope (one item, "latest wins")
                    // so a restart re-sends it instead of losing
                    // the whole offline queue. Only when at least
                    // one peer was queued for, and only when the
                    // envelope carries its hash (clipboard
                    // envelopes always do — the hash is how the
                    // worker recognises it again below). With no
                    // paired peers there is nobody to send to: drop
                    // the persisted copy too, so a restart does not
                    // keep re-queueing an undeliverable item.
                    //
                    // Round 2, #39: offline recovery is a separate
                    // setting from history — when it is off, nothing
                    // is persisted and any stored item is discarded.
                    // And the secret filter applies here too: a
                    // clip that looks like a password/token is never
                    // written to disk for re-send (history has had
                    // this filter since #5; the pending path did not).
                    if is_clipboard {
                        let settings = state.store.load_settings().unwrap_or_default();
                        if !settings.offline_clipboard_recovery {
                            if let Err(e) = state.store.clear_pending_clipboard() {
                                state.push_log(
                                    "warn",
                                    format!("failed to discard pending clipboard: {e}"),
                                );
                            }
                            persisted_clipboard = None;
                        } else if paired.is_empty() {
                            if let Err(e) = state.store.clear_pending_clipboard() {
                                state.push_log(
                                    "warn",
                                    format!("failed to clear pending clipboard: {e}"),
                                );
                            }
                            persisted_clipboard = None;
                        } else if let Some(hash) = env.hash.clone() {
                            let secret = settings.pending_filter_secrets
                                && matches!(env.msg_type, MessageType::ClipboardText)
                                && env
                                    .text
                                    .as_deref()
                                    .is_some_and(macwinsync_core::history::looks_like_secret);
                            if secret {
                                state.push_log(
                                    "info",
                                    "skipped persisting a suspected secret as the \
                                     pending clipboard item"
                                        .to_string(),
                                );
                            } else if let Err(e) = state.store.save_pending_clipboard(&env) {
                                state.push_log(
                                    "warn",
                                    format!("failed to persist pending clipboard: {e}"),
                                );
                            } else {
                                persisted_clipboard = Some(hash);
                            }
                        }
                    }
                    prune_now = true;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if macwinsync_core::now_ms().saturating_sub(last_prune_ms) >= 1000 {
                        prune_now = true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // Reuse the periodic pairing snapshot. After sleep neither side
            // may have traffic, and heartbeats only run on live sockets.
            let mut idle_dials = std::collections::HashSet::new();
            let reset_backoff = state.reset_backoff.swap(false, Ordering::SeqCst);
            if prune_now || reset_backoff {
                // Prune state for peers that are no longer paired.
                let paired = state.store.load_paired().unwrap_or_default();
                let ids: std::collections::HashSet<&str> =
                    paired.iter().map(|d| d.id.as_str()).collect();
                for peer in &paired {
                    if needs_idle_dial(
                        &state.identity.id,
                        &peer.id,
                        state.get_conn(&peer.id).is_some(),
                    ) {
                        idle_dials.insert(peer.id.clone());
                    }
                }
                let mut dropped = 0usize;
                prio.retain(|id, q| {
                    if ids.contains(id.as_str()) {
                        true
                    } else {
                        dropped += q.len();
                        false
                    }
                });
                bulk.retain(|id, q| {
                    if ids.contains(id.as_str()) {
                        true
                    } else {
                        dropped += q.len();
                        false
                    }
                });
                // Transfer tasks go with the peer too (Round 2, #36):
                // a task for an unpaired peer must never send after
                // the unpair, and its outbox_depth count goes with it.
                tasks.retain(|id, q| {
                    if ids.contains(id.as_str()) {
                        true
                    } else {
                        dropped += q.len();
                        false
                    }
                });
                if dropped > 0 {
                    state.outbox_depth.fetch_sub(dropped, Ordering::SeqCst);
                }
                backoffs.retain(|id, _| ids.contains(id.as_str()));
                // Per-peer bandwidth measurements go with the peer
                // (Phase 2, #9): an unpaired peer must not keep a
                // stale measurement that would size a future
                // peer's chunks or timeouts.
                lock_or_recover(&state.send_bps, "send_bps", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                // Heartbeat state is per-connection and cleared by
                // drop_conn, but an unpaired peer with no live
                // connection could still hold an entry — prune it
                // with the rest (Phase 1, #6).
                lock_or_recover(&state.peer_pong_caps, "peer_pong_caps", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                lock_or_recover(&state.peer_heartbeat, "peer_heartbeat", &state.file_logger)
                    .retain(|id, _| ids.contains(id.as_str()));
                lock_or_recover(
                    &state.peer_sends_heartbeat,
                    "peer_sends_heartbeat",
                    &state.file_logger,
                )
                .retain(|id| ids.contains(id.as_str()));
                bulk_drop_warned.retain(|id| ids.contains(id.as_str()));
                task_drop_warned.retain(|id| ids.contains(id.as_str()));
                // Files whose FileDone went out but whose FileAck
                // never arrived (Round 2, #36) go with the peer too
                // — an unpaired peer will never ack them.
                state.prune_files_awaiting_save(&ids);
                // The image warn-once flag lives in AppState and is
                // pruned here alongside the local one (review S7).
                state
                    .image_drop_warned
                    .lock()
                    .unwrap()
                    .retain(|id| ids.contains(id.as_str()));
                let conn_ids: Vec<String> =
                    lock_or_recover(&state.conns, "conns", &state.file_logger)
                        .keys()
                        .cloned()
                        .collect();
                for id in conn_ids {
                    if !ids.contains(id.as_str()) {
                        if let Some(c) = state.get_conn(&id) {
                            state.drop_conn(&id, &c);
                        }
                    }
                }
                last_prune_ms = macwinsync_core::now_ms();
            }
            // Drain file envelopes into the per-peer bulk queues
            // (bounded per tick so clipboard keeps its turn).
            for _ in 0..64 {
                match file_rx.try_recv() {
                    Ok((peer_id, env)) => {
                        let q = bulk.entry(peer_id).or_default();
                        if q.len() >= BULK_CAP {
                            q.pop_front();
                        } else {
                            state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                        }
                        q.push_back(env);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            // Drain transfer-task requests into the per-peer task
            // queues (Round 2, #36), merging with any task already
            // queued for the same file. A task counts as one item in
            // `outbox_depth`, like one queued envelope.
            for _ in 0..64 {
                match task_rx.try_recv() {
                    Ok(req) => {
                        let peer_id = req.peer_id.clone();
                        // Resume visibility (Phase 2, #10): a
                        // FileRequest that rewinds a task to the
                        // receiver's offset is worth one log line,
                        // like the old eager sender logged it.
                        let resume_log = match req.resume_from {
                            Some(off) if off > 0 => Some((req.entry.path.clone(), off)),
                            _ => None,
                        };
                        let q = tasks.entry(peer_id.clone()).or_default();
                        match merge_transfer_task(q, req, MAX_TASKS_PER_PEER) {
                            MergeOutcome::Queued => {
                                state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                            }
                            MergeOutcome::DroppedAtCap => {
                                // Warn once per peer; the manifest
                                // cycle re-drives the file.
                                if task_drop_warned.insert(peer_id.clone()) {
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "dropping file transfer tasks for peer {} (task queue full at {} per peer); the manifest cycle re-drives them",
                                            short_id(&peer_id),
                                            MAX_TASKS_PER_PEER
                                        ),
                                    );
                                }
                            }
                            MergeOutcome::Reconciled => {
                                if let Some((path, off)) = resume_log {
                                    state.push_log(
                                        "info",
                                        format!(
                                            "resuming file {} to peer {} from {} bytes",
                                            path,
                                            short_id(&peer_id),
                                            off
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            let now = macwinsync_core::now_ms();
            // Phase 1, #1/#2/#8: a wake or network change resets the
            // per-peer exponential backoff — the next attempt runs
            // now, not after the backed-off delay. This is the same
            // flag the Phase 1a wake handler sets; the backoff state
            // it clears is now the `backoffs` map, not a fixed 5 s.
            if reset_backoff {
                backoffs.clear();
            }
            let peers = lock_or_recover(&state.peers, "peers", &state.file_logger).clone();
            // Drain per-peer dial results (Issue #12) before the
            // per-peer send loop: only Failed records backoff and
            // evicts the discovered peer (stale address — same as
            // the old synchronous path). The backoff gate in the
            // loop below stops the same peer being re-dialled in
            // this very iteration. A successful dial leaves the
            // connection in the map for the send loop, and
            // NotDialer is not a failure at all.
            while let Ok((peer_id, outcome)) = dial_rx.try_recv() {
                dial_in_flight.remove(&peer_id);
                if matches!(outcome, DialOutcome::Failed) {
                    lock_or_recover(&state.peers, "peers", &state.file_logger).remove(&peer_id);
                    backoffs
                        .entry(peer_id)
                        .or_default()
                        .record_failure(macwinsync_core::now_ms());
                }
            }
            // Heartbeat (B4): keep idle connections alive and prove
            // both directions still work. One Ping per peer every
            // HEARTBEAT_INTERVAL_MS, only when no Ping is already
            // queued for that peer.
            let live_peers: Vec<String> =
                lock_or_recover(&state.conns, "conns", &state.file_logger)
                    .keys()
                    .cloned()
                    .collect();
            for peer_id in live_peers {
                // Missed-Pong drop (Phase 1, #6): a Pong-capable peer
                // that left MAX_MISSED_HEARTBEATS Pings unanswered
                // is presumed wedged — drop it so the sender redials
                // (with backoff, below), and clear its activity so
                // the status stops claiming Online at once instead
                // of for the rest of the 10 s recency window.
                // Legacy peers never reach this branch: they never
                // advertise the capability, so they are never
                // counted, never dropped, and keep working exactly
                // as before.
                if drop_for_missed_heartbeats(
                    state.peer_pong_capable(&peer_id),
                    state.missed_heartbeats(&peer_id),
                ) {
                    state.push_log(
                        "warn",
                        format!(
                            "peer {} missed {} heartbeats; dropping connection",
                            short_id(&peer_id),
                            MAX_MISSED_HEARTBEATS
                        ),
                    );
                    if let Some(c) = state.get_conn(&peer_id) {
                        state.drop_conn(&peer_id, &c);
                    }
                    state.clear_peer_activity(&peer_id);
                    backoffs
                        .entry(peer_id.clone())
                        .or_default()
                        .record_failure(now);
                    last_ping_ms.remove(&peer_id);
                    continue;
                }
                let last_ping = last_ping_ms.get(&peer_id).copied().unwrap_or(0);
                if !ping_due(now, last_ping) {
                    continue;
                }
                let has_ping = prio
                    .get(&peer_id)
                    .map(|q| q.iter().any(|(_, e)| e.msg_type == MessageType::Ping))
                    .unwrap_or(false);
                if has_ping {
                    continue;
                }
                // Real seq (Phase 1, #6): the peer echoes it in its
                // Pong. 1-based and monotonic per peer; the
                // heartbeat tracker copes with reconnects and
                // re-sends, so the counter is never reset here.
                let seq = ping_seq.entry(peer_id.clone()).or_insert(0);
                *seq += 1;
                prio.entry(peer_id.clone()).or_default().push_back((
                    std::time::Instant::now(),
                    Envelope::ping(&state.identity.id, *seq, now),
                ));
                state.outbox_depth.fetch_add(1, Ordering::SeqCst);
                last_ping_ms.insert(peer_id, now);
            }
            // Collect the peer ids first: sending borrows the queues.
            let mut peer_ids: Vec<String> = prio
                .keys()
                .chain(bulk.keys())
                .chain(tasks.keys())
                .chain(idle_dials.iter())
                .cloned()
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect();
            peer_ids.sort();
            bulk_pending = false;
            for peer_id in peer_ids {
                let has_prio = prio.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                let has_bulk = bulk.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                let has_tasks = tasks.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false);
                if !has_prio && !has_bulk && !has_tasks && !idle_dials.contains(&peer_id) {
                    continue;
                }
                if now
                    < backoffs
                        .get(&peer_id)
                        .map(|b| b.next_attempt_ms())
                        .unwrap_or(0)
                {
                    continue;
                }
                let addrs = match peers.get(&peer_id) {
                    Some(a) if !a.is_empty() => a.clone(),
                    // v0.4.2: discovery may never deliver this peer
                    // (blocked mDNS). The address it was last reached
                    // at still works, so keep the queue alive instead
                    // of dropping it silently.
                    _ => {
                        let remembered = state.store.peer_addrs(&peer_id);
                        if remembered.is_empty() {
                            continue; // never reached yet; keep queued
                        }
                        remembered
                    }
                };
                let conn = match state.get_conn(&peer_id) {
                    Some(c) => c,
                    None => {
                        // Issue #12: dial on a per-peer thread, never
                        // on this worker. One peer's 3 s-per-address
                        // dial used to block every other peer's
                        // clipboard; now the envelopes stay queued
                        // and the worker moves on to the next peer.
                        if dial_in_flight.contains(&peer_id) {
                            continue;
                        }
                        // Tie-break: only the larger device id dials;
                        // the smaller side waits for the inbound
                        // connection instead of racing it.
                        if !macwinsync_core::transport::is_designated_dialer(
                            &state.identity.id,
                            &peer_id,
                        ) {
                            continue;
                        }
                        dial_in_flight.insert(peer_id.clone());
                        let dial_state = state.clone();
                        let dial_addrs = addrs.clone();
                        let dial_peer = peer_id.clone();
                        let dial_tx = dial_tx.clone();
                        std::thread::spawn(move || {
                            // A panic must not leak the in-flight
                            // entry (that peer would never be dialled
                            // again): report it as Failed, so the
                            // worker backs off and retries like any
                            // other failed dial.
                            let outcome =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    connect_and_register(&dial_state, &dial_peer, &dial_addrs)
                                }))
                                .unwrap_or(DialOutcome::Failed);
                            let _ = dial_tx.send((dial_peer, outcome));
                        });
                        continue;
                    }
                };
                // Priority first: clipboard drains fully (bounded).
                let mut sent_any = false;
                for _ in 0..10 {
                    let Some(queue) = prio.get(&peer_id) else {
                        break;
                    };
                    // Leave queued copies in order while allowing heartbeat traffic.
                    let index = if state.pauses().clipboard_paused() {
                        let Some(i) = queue.iter().position(|(_, env)| {
                            !matches!(
                                env.msg_type,
                                MessageType::ClipboardText | MessageType::ClipboardImage
                            )
                        }) else {
                            break;
                        };
                        i
                    } else {
                        0
                    };
                    let Some((queued_at, env)) = queue.get(index).cloned() else {
                        break;
                    };
                    // Capability gating (v0.4): never send a clipboard
                    // image to a peer that has not advertised image
                    // support — a v0.3.4 peer parses it as Unknown and
                    // drops it, but the sender would keep it queued
                    // and retry forever. Drop it and warn once per
                    // peer; the user can still copy text to that peer.
                    if drop_image_for_peer(&env, state.peer_image_capable(&peer_id)) {
                        prio.get_mut(&peer_id).unwrap().remove(index);
                        state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                        if state
                            .image_drop_warned
                            .lock()
                            .unwrap()
                            .insert(peer_id.clone())
                        {
                            state.push_log(
                                "warn",
                                format!(
                                    "dropping clipboard image for peer {} (no image support)",
                                    short_id(&peer_id)
                                ),
                            );
                        }
                        continue;
                    }
                    let is_clipboard = matches!(
                        env.msg_type,
                        MessageType::ClipboardText | MessageType::ClipboardImage
                    );
                    // Never block on the connection mutex: the reader
                    // holds it for `READ_POLL_TIMEOUT` at a time and
                    // would otherwise starve this worker — measured
                    // 14.4 s between "clipboard queued" and "sent" on
                    // macOS before this change. Leaving the envelope at
                    // the queue head and retrying in `BULK_BUSY_WAIT`
                    // keeps the worker responsive.
                    let measured_bps = state.peer_send_bps(&peer_id);
                    let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                        Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                        Err(_) => {
                            conn_busy = true;
                            break;
                        }
                    };
                    match sent {
                        Ok(()) => {
                            prio.get_mut(&peer_id).unwrap().remove(index);
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            backoffs.remove(&peer_id);
                            sent_any = true;
                            // Bandwidth measurement (Phase 2, #9):
                            // a successful send feeds the per-peer
                            // EWMA the adaptive timeout and chunk
                            // sizing read.
                            state.note_send_sample(&peer_id, frame_bytes, elapsed);
                            // Clipboard queue wait (Round 2, #36): how
                            // long this envelope sat in the outbox
                            // behind file traffic. A paste that waited
                            // over a second is worth a log line; the
                            // per-peer wait is shown in the status
                            // window, so clipboard latency behind a
                            // big transfer is measurable, not just felt.
                            if is_clipboard {
                                let wait_ms = queued_at.elapsed().as_millis() as u64;
                                state.note_clipboard_wait(&peer_id, wait_ms);
                                if wait_ms >= CLIPBOARD_WAIT_WARN_MS {
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "clipboard to peer {} waited {wait_ms} ms in the outbox",
                                            short_id(&peer_id)
                                        ),
                                    );
                                }
                            }
                            // Heartbeat bookkeeping (Phase 1, #6): a
                            // Ping that actually went out starts the
                            // wait for its Pong.
                            if env.msg_type == MessageType::Ping {
                                state.note_ping_sent(&peer_id, env.seq);
                            }
                            state.record_send_activity(&peer_id);
                            if is_clipboard {
                                state.record_sync_sent(&peer_id);
                            }
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            backoffs
                                .entry(peer_id.clone())
                                .or_default()
                                .record_failure(macwinsync_core::now_ms());
                            break;
                        }
                    }
                }
                if state.get_conn(&peer_id).is_none() {
                    continue; // connection dropped above; retry later
                }
                // Bulk next, up to 256 KiB per tick per peer. Since
                // Round 2, #36 this queue holds only file *control*
                // envelopes (manifest pages, deletes, requests) — file
                // data travels as transfer tasks below, so a chunk can
                // no longer be dropped mid-stream here.
                let mut budget: usize = 256 * 1024;
                while let Some(env) = bulk.get(&peer_id).and_then(|q| q.front()).cloned() {
                    // Review fix (v0.3.0): paused means no file sync
                    // at all — leave file envelopes queued; they go
                    // out after resume.
                    if state.pauses().files_paused() {
                        break;
                    }
                    // Capability gating (A1): never send a file
                    // envelope to a peer that has not advertised
                    // file-sync capability. Drop it and warn once
                    // per peer — the 60 s manifest cycle re-drives
                    // the transfer if the peer later becomes capable.
                    if drop_file_for_peer(&env, state.peer_file_capable(&peer_id)) {
                        bulk.get_mut(&peer_id).unwrap().pop_front();
                        state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                        if bulk_drop_warned.insert(peer_id.clone()) {
                            state.push_log(
                                "warn",
                                format!(
                                    "dropping file envelopes for peer {} (no file-sync capability)",
                                    short_id(&peer_id)
                                ),
                            );
                        }
                        continue;
                    }
                    let cost = bulk_envelope_cost(&env);
                    if cost > budget && sent_any {
                        break;
                    }
                    let measured_bps = state.peer_send_bps(&peer_id);
                    let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                        Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                        Err(_) => {
                            // Reader holds the connection; keep the
                            // envelope queued and come back in
                            // `BULK_BUSY_WAIT`.
                            conn_busy = true;
                            break;
                        }
                    };
                    match sent {
                        Ok(()) => {
                            bulk.get_mut(&peer_id).unwrap().pop_front();
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            backoffs.remove(&peer_id);
                            sent_any = true;
                            bulk_pending = true;
                            // Bandwidth measurement (Phase 2, #9):
                            // every delivered envelope refines the
                            // per-peer EWMA, so the next chunk's
                            // timeout and size track the real link.
                            state.note_send_sample(&peer_id, frame_bytes, elapsed);
                            state.record_send_activity(&peer_id);
                            budget = budget.saturating_sub(cost);
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            backoffs
                                .entry(peer_id.clone())
                                .or_default()
                                .record_failure(macwinsync_core::now_ms());
                            break;
                        }
                    }
                }
                if state.get_conn(&peer_id).is_none() {
                    continue; // connection dropped above; retry later
                }
                // Transfer tasks next (Round 2, #36): work the head
                // task within the remaining per-tick budget, reading
                // chunks from disk as they are sent. A task that
                // fails here (connection dropped, file unreadable)
                // keeps its offset or is dropped whole — never
                // half-sent with a chunk missing mid-stream.
                while tasks.get(&peer_id).map(|q| !q.is_empty()).unwrap_or(false) {
                    // Review fix (v0.3.0): paused means no file sync
                    // at all — leave tasks queued; they go out after
                    // resume.
                    if state.pauses().files_paused() {
                        break;
                    }
                    let (entry, next_offset, meta_sent) =
                        match tasks.get(&peer_id).and_then(|q| q.front()) {
                            Some(t) => (t.entry.clone(), t.next_offset, t.meta_sent),
                            None => break,
                        };
                    // The file was deleted locally after this task
                    // started, and the delete is already queued ahead
                    // of it: stop the task (no FileDone, so the
                    // receiver never commits the stale bytes).
                    if bulk_has_delete_for(&bulk, &peer_id, &entry.path) {
                        tasks.get_mut(&peer_id).unwrap().pop_front();
                        state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                        state.push_log(
                            "info",
                            format!(
                                "dropping file transfer for {} to peer {}: file deleted locally",
                                entry.path,
                                short_id(&peer_id)
                            ),
                        );
                        continue;
                    }
                    if !meta_sent {
                        let env = Envelope::file_meta(
                            &state.identity.id,
                            state.next_file_seq(),
                            now,
                            &entry,
                        );
                        let cost = envelope_frame_bytes(&env);
                        if cost > budget && sent_any {
                            break;
                        }
                        let measured_bps = state.peer_send_bps(&peer_id);
                        let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                            Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                            Err(_) => {
                                conn_busy = true;
                                break;
                            }
                        };
                        match sent {
                            Ok(()) => {
                                state.note_send_sample(&peer_id, frame_bytes, elapsed);
                                state.record_send_activity(&peer_id);
                                budget = budget.saturating_sub(cost);
                                sent_any = true;
                                bulk_pending = true;
                                if let Some(t) = tasks.get_mut(&peer_id).and_then(|q| q.front_mut())
                                {
                                    t.meta_sent = true;
                                }
                            }
                            Err(_) => {
                                state.drop_conn(&peer_id, &conn);
                                backoffs
                                    .entry(peer_id.clone())
                                    .or_default()
                                    .record_failure(macwinsync_core::now_ms());
                                break;
                            }
                        }
                        continue;
                    }
                    if next_offset >= entry.size {
                        // All chunks sent: FileDone, then pop the
                        // task. The file is "sent" now; the peer's
                        // FileAck (Round 2, #36) later confirms it
                        // actually saved the file.
                        let env = Envelope::file_done(
                            &state.identity.id,
                            state.next_file_seq(),
                            now,
                            &entry,
                        );
                        let cost = envelope_frame_bytes(&env);
                        if cost > budget && sent_any {
                            break;
                        }
                        let measured_bps = state.peer_send_bps(&peer_id);
                        let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                            Ok(mut guard) => {
                                let result = send_envelope_timed(&mut guard, &env, measured_bps);
                                // Register before the reader can acquire this connection.
                                if result.0.is_ok() {
                                    state.progress.lock().unwrap().finish(
                                        &peer_id,
                                        false,
                                        &entry.path,
                                    );
                                    state.note_file_sent(&peer_id, &entry.path, &entry.hash);
                                }
                                result
                            }
                            Err(_) => {
                                conn_busy = true;
                                break;
                            }
                        };
                        match sent {
                            Ok(()) => {
                                tasks.get_mut(&peer_id).unwrap().pop_front();
                                state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                                backoffs.remove(&peer_id);
                                sent_any = true;
                                bulk_pending = true;
                                state.note_send_sample(&peer_id, frame_bytes, elapsed);
                                state.record_send_activity(&peer_id);
                                budget = budget.saturating_sub(cost);
                                state.push_log(
                                    "info",
                                    format!(
                                        "sent file {} to peer {} (awaiting peer save)",
                                        entry.path,
                                        short_id(&peer_id)
                                    ),
                                );
                            }
                            Err(_) => {
                                state.drop_conn(&peer_id, &conn);
                                backoffs
                                    .entry(peer_id.clone())
                                    .or_default()
                                    .record_failure(macwinsync_core::now_ms());
                                break;
                            }
                        }
                        continue;
                    }
                    // Next chunk, sized to the peer's measured
                    // bandwidth (Phase 2, #9). The planned size
                    // gates the budget check; the actual bytes sent
                    // are subtracted.
                    let chunk_bytes = chunk_bytes_for(state.peer_send_bps(&peer_id), entry.size);
                    if chunk_bytes > budget && sent_any {
                        break;
                    }
                    let root =
                        lock_or_recover(&state.file_engine, "file_engine", &state.file_logger)
                            .root()
                            .to_path_buf();
                    let chunk = match read_chunk_sized(&root, &entry.path, next_offset, chunk_bytes)
                    {
                        Ok(c) if !c.is_empty() => c,
                        _ => {
                            // File vanished or became unreadable
                            // mid-send: drop the task whole; the next
                            // scan retries it.
                            tasks.get_mut(&peer_id).unwrap().pop_front();
                            state.outbox_depth.fetch_sub(1, Ordering::SeqCst);
                            state.push_log(
                                "warn",
                                format!(
                                    "dropping file transfer for {} to peer {}: file unreadable mid-send",
                                    entry.path,
                                    short_id(&peer_id)
                                ),
                            );
                            continue;
                        }
                    };
                    let env = Envelope::file_chunk(
                        &state.identity.id,
                        state.next_file_seq(),
                        now,
                        &entry.path,
                        next_offset,
                        &B64.encode(&chunk),
                    );
                    let measured_bps = state.peer_send_bps(&peer_id);
                    let (sent, frame_bytes, elapsed) = match conn.try_lock() {
                        Ok(mut guard) => send_envelope_timed(&mut guard, &env, measured_bps),
                        Err(_) => {
                            conn_busy = true;
                            break;
                        }
                    };
                    match sent {
                        Ok(()) => {
                            state.note_send_sample(&peer_id, frame_bytes, elapsed);
                            state.record_send_activity(&peer_id);
                            budget = budget.saturating_sub(chunk.len());
                            sent_any = true;
                            bulk_pending = true;
                            if let Some(t) = tasks.get_mut(&peer_id).and_then(|q| q.front_mut()) {
                                t.next_offset += chunk.len() as u64;
                                state.progress.lock().unwrap().record(
                                    &peer_id,
                                    false,
                                    &entry,
                                    t.next_offset,
                                );
                            }
                        }
                        Err(_) => {
                            state.drop_conn(&peer_id, &conn);
                            backoffs
                                .entry(peer_id.clone())
                                .or_default()
                                .record_failure(macwinsync_core::now_ms());
                            break;
                        }
                    }
                }
            }
            // Phase 3, #11: the persisted pending clipboard item is
            // done once no peer outbox still holds it — delivered,
            // dropped as undeliverable (e.g. an image for a peer
            // without image support), or pruned with an unpaired
            // peer. Clear the file so a later restart does not
            // re-send a copy every peer already has. Runs every
            // loop pass (at least every IDLE_WAIT), so the file
            // never lingers long after delivery.
            if let Some(hash) = &persisted_clipboard {
                let still_queued = prio.values().any(|q| {
                    q.iter()
                        .any(|(_, e)| e.hash.as_deref() == Some(hash.as_str()))
                });
                if !still_queued {
                    if let Err(e) = state.store.clear_pending_clipboard() {
                        state.push_log("warn", format!("failed to clear pending clipboard: {e}"));
                    }
                    persisted_clipboard = None;
                }
            }
        }
    });
}

/// Queue one local file for sending to one peer (Round 2, #36): a
/// single transfer task, worked by the sender worker on demand —
/// FileMeta, then chunks read from disk as they are sent, then
/// FileDone. A file that vanished or became unreadable mid-send is
/// dropped by the worker; the next scan retries it.
///
/// `resume_from` is Some(offset) when the peer asked for this file
/// and already holds that many bytes (FileRequest, Phase 2, #10):
/// the task rewinds to the receiver's offset instead of restarting.
/// None is a local push (scanner Upsert): an existing task for the
/// same version is left alone, and a fresh task starts at 0. Chunks
/// are sized to the peer's measured bandwidth (Phase 2, #9) when the
/// worker reads them: full 64 KiB on a fast or unmeasured link,
/// smaller on a slow one, so one frame fits inside the adaptive
/// write timeout.
pub(crate) fn send_file_to_peer(
    state: &Arc<AppState>,
    peer_id: &str,
    entry: &FileEntry,
    resume_from: Option<u64>,
) {
    // Capability gating (A1): never send file envelopes to a peer
    // that has not advertised file-sync capability.
    if !state.peer_file_capable(peer_id) {
        return;
    }
    let _ = state.file_task_tx.send(FileTransferRequest {
        peer_id: peer_id.to_string(),
        entry: entry.clone(),
        resume_from,
    });
}

/// Whether a peer is dropped for unanswered heartbeat Pings: only a
/// peer that advertised Pong support (Phase 1, #6) is counted, and
/// only after `MAX_MISSED_HEARTBEATS` Pings went unanswered. A legacy
/// peer never advertises the capability and is never dropped here.
fn drop_for_missed_heartbeats(pong_capable: bool, missed: u32) -> bool {
    pong_capable && missed >= MAX_MISSED_HEARTBEATS
}

/// Whether a clipboard image envelope must be dropped for this peer:
/// a peer that never advertised image support (v0.4) parses it as
/// Unknown and drops it, so the sender drops it once and warns
/// instead of retrying it forever.
fn drop_image_for_peer(env: &Envelope, peer_image_capable: bool) -> bool {
    env.is_image_type() && !peer_image_capable
}

/// Whether a file envelope must be dropped for this peer: a peer
/// that never advertised file-sync capability (A1) cannot parse file
/// envelopes at all. Dropped once with a warn; the 60 s manifest
/// cycle re-drives the transfer if the peer later becomes capable.
fn drop_file_for_peer(env: &Envelope, peer_file_capable: bool) -> bool {
    env.is_file_type() && !peer_file_capable
}

/// Bulk-queue cost of one envelope: a chunk's base64 payload is ~3/4
/// data, so the cost is its decoded size; an envelope with no
/// payload (e.g. a Ping) costs the 1024-byte default.
fn bulk_envelope_cost(env: &Envelope) -> usize {
    env.data.as_ref().map(|d| d.len() * 3 / 4).unwrap_or(1024)
}

/// Whether a heartbeat Ping is due for a peer whose last Ping went
/// out at `last_ping_ms`: one Ping per `HEARTBEAT_INTERVAL_MS`.
fn ping_due(now: u64, last_ping_ms: u64) -> bool {
    now.saturating_sub(last_ping_ms) >= HEARTBEAT_INTERVAL_MS
}

fn needs_idle_dial(local: &str, peer: &str, connected: bool) -> bool {
    !connected && macwinsync_core::transport::is_designated_dialer(local, peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_reconnect_is_one_sided_and_stops_on_connect() {
        assert!(needs_idle_dial("cff", "430", false));
        assert!(!needs_idle_dial("430", "cff", false));
        assert!(!needs_idle_dial("cff", "430", true));
    }

    #[test]
    fn drop_for_missed_heartbeats_only_counts_pong_capable_peers() {
        // A Pong-capable peer that left MAX_MISSED_HEARTBEATS Pings
        // unanswered is dropped; a legacy peer that never advertised
        // Pong support is never dropped for missing Pongs.
        assert!(drop_for_missed_heartbeats(true, MAX_MISSED_HEARTBEATS));
        assert!(drop_for_missed_heartbeats(true, MAX_MISSED_HEARTBEATS + 5));
        assert!(!drop_for_missed_heartbeats(true, MAX_MISSED_HEARTBEATS - 1));
        assert!(!drop_for_missed_heartbeats(
            false,
            MAX_MISSED_HEARTBEATS + 5
        ));
        assert!(!drop_for_missed_heartbeats(false, 0));
    }

    #[test]
    fn drop_image_for_peer_only_without_image_support() {
        let image = Envelope::clipboard_image("peer", 1, 0, &[1, 2, 3]);
        let text = Envelope::clipboard_text("peer", 1, 0, "hello");
        assert!(drop_image_for_peer(&image, false));
        assert!(!drop_image_for_peer(&image, true));
        assert!(!drop_image_for_peer(&text, false));
    }

    #[test]
    fn drop_file_for_peer_only_without_file_support() {
        let manifest = Envelope::file_manifest("peer", 1, 0, vec![]);
        let text = Envelope::clipboard_text("peer", 1, 0, "hello");
        assert!(drop_file_for_peer(&manifest, false));
        assert!(!drop_file_for_peer(&manifest, true));
        assert!(!drop_file_for_peer(&text, false));
    }

    #[test]
    fn bulk_envelope_cost_is_decoded_size_or_default() {
        // A 4-char base64 payload decodes to 3 bytes.
        let chunk = Envelope::file_chunk("peer", 1, 0, "a.txt", 0, "AAAA");
        assert_eq!(bulk_envelope_cost(&chunk), 3);
        // No payload (e.g. a Ping): the 1024-byte default.
        let ping = Envelope::ping("peer", 1, 0);
        assert_eq!(bulk_envelope_cost(&ping), 1024);
    }

    #[test]
    fn ping_due_after_heartbeat_interval() {
        assert!(ping_due(HEARTBEAT_INTERVAL_MS, 0));
        assert!(ping_due(HEARTBEAT_INTERVAL_MS + 1, 1));
        assert!(!ping_due(HEARTBEAT_INTERVAL_MS - 1, 0));
        // Clock skew backwards never makes a Ping due.
        assert!(!ping_due(0, HEARTBEAT_INTERVAL_MS));
    }

    fn task_entry(path: &str, hash: &str, size: u64) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            size,
            hash: hash.to_string(),
            mtime_ms: 1000,
        }
    }

    fn task_req(peer: &str, entry: FileEntry, resume_from: Option<u64>) -> FileTransferRequest {
        FileTransferRequest {
            peer_id: peer.to_string(),
            entry,
            resume_from,
        }
    }

    #[test]
    fn merge_transfer_task_queues_new_and_reconciles_same_version() {
        // Round 2, #36: a new file queues; a FileRequest for the
        // same version rewinds the task to the receiver's offset and
        // clears meta_sent (the FileMeta is re-sent); a local push
        // for the same version leaves the task alone.
        let mut q: VecDeque<FileTransferTask> = VecDeque::new();
        let entry = task_entry("a.txt", "hash-a", 1000);
        assert_eq!(
            merge_transfer_task(&mut q, task_req("peer", entry.clone(), None), 4),
            MergeOutcome::Queued
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].next_offset, 0);
        assert!(!q[0].meta_sent);
        // Simulate progress, then a FileRequest at the receiver's
        // offset: the task rewinds and the meta is re-sent.
        q[0].next_offset = 700;
        q[0].meta_sent = true;
        assert_eq!(
            merge_transfer_task(&mut q, task_req("peer", entry.clone(), Some(500)), 4),
            MergeOutcome::Reconciled
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].next_offset, 500);
        assert!(!q[0].meta_sent);
        // A local push for the same version leaves it alone.
        q[0].next_offset = 800;
        q[0].meta_sent = true;
        assert_eq!(
            merge_transfer_task(&mut q, task_req("peer", entry.clone(), None), 4),
            MergeOutcome::Reconciled
        );
        assert_eq!(q[0].next_offset, 800);
        assert!(q[0].meta_sent);
    }

    #[test]
    fn merge_transfer_task_replaces_a_changed_version() {
        // Same path, different hash: the old version is no longer
        // worth sending — the task is replaced, not duplicated.
        let mut q: VecDeque<FileTransferTask> = VecDeque::new();
        let v1 = task_entry("a.txt", "hash-v1", 1000);
        let v2 = task_entry("a.txt", "hash-v2", 2000);
        assert_eq!(
            merge_transfer_task(&mut q, task_req("peer", v1, None), 4),
            MergeOutcome::Queued
        );
        q[0].next_offset = 900;
        q[0].meta_sent = true;
        assert_eq!(
            merge_transfer_task(&mut q, task_req("peer", v2, Some(0)), 4),
            MergeOutcome::Reconciled
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].entry.hash, "hash-v2");
        assert_eq!(q[0].next_offset, 0);
        assert!(!q[0].meta_sent);
    }

    #[test]
    fn merge_transfer_task_drops_new_paths_at_the_cap() {
        // The per-peer cap bounds the queue; a new path past it is
        // dropped (the manifest cycle re-drives it), while
        // reconciling an existing task still works at the cap.
        let mut q: VecDeque<FileTransferTask> = VecDeque::new();
        assert_eq!(
            merge_transfer_task(
                &mut q,
                task_req("peer", task_entry("a.txt", "h1", 10), None),
                1
            ),
            MergeOutcome::Queued
        );
        assert_eq!(
            merge_transfer_task(
                &mut q,
                task_req("peer", task_entry("b.txt", "h2", 10), None),
                1
            ),
            MergeOutcome::DroppedAtCap
        );
        assert_eq!(q.len(), 1);
        // Reconciling the queued task at the cap is not a drop.
        assert_eq!(
            merge_transfer_task(
                &mut q,
                task_req("peer", task_entry("a.txt", "h1", 10), Some(5)),
                1
            ),
            MergeOutcome::Reconciled
        );
        assert_eq!(q[0].next_offset, 5);
    }

    #[test]
    fn bulk_has_delete_for_only_matches_the_same_path() {
        // Round 2, #36: a pending FileDelete stops the task for its
        // own path only — other paths keep transferring.
        let mut bulk: HashMap<String, VecDeque<Envelope>> = HashMap::new();
        let delete =
            Envelope::file_delete_with_target("dev", 1, 100, "gone.txt", 2000, Some("hash"));
        bulk.entry("peer".to_string())
            .or_default()
            .push_back(delete);
        assert!(bulk_has_delete_for(&bulk, "peer", "gone.txt"));
        assert!(!bulk_has_delete_for(&bulk, "peer", "kept.txt"));
        assert!(!bulk_has_delete_for(&bulk, "other", "gone.txt"));
        assert!(!bulk_has_delete_for(&HashMap::new(), "peer", "gone.txt"));
    }
}
