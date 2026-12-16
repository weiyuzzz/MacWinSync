//! The inbound side: the TLS server, the per-connection reader
//! threads that apply every envelope a peer sends, and the Hello
//! handshake that identifies a peer by certificate fingerprint.

use crate::consts::MAX_SYNC_CONNECTIONS;
use crate::consts::READ_POLL_TIMEOUT;
use crate::consts::READ_YIELD;
use crate::consts::SYNC_READ_TIMEOUT;
use crate::consts::WRITE_TIMEOUT;
use crate::logger::lock_or_recover;
use crate::sender::send_envelope_timed;
use crate::sender::send_file_to_peer;
use crate::state::AppState;
use crate::state::SharedConn;
use crate::util::short_id;
use macwinsync_core::clipboard::{decode_png, Clipboard, SystemClipboard};
use macwinsync_core::filesync::{
    ChunkDecision, DeleteOutcome, DoneDecision, MetaDecision, RemoteAction,
};
use macwinsync_core::history::{HistoryEntry, HistorySource};
use macwinsync_core::protocol::{
    Envelope, FileEntry, MessageType, CAP_CLIPBOARD_IMAGE, CAP_FILE_SYNC, CAP_HEARTBEAT_ACK,
};
use macwinsync_core::sync::AppliedClipboard;
use macwinsync_core::transport::{
    accept_tls, build_server_config, peer_fingerprint, recv_envelope_buffered, FrameReceiver,
    RecvStatus,
};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// TLS server: accepts pinned peers and applies their clipboard text.
/// The listener is bound in main() by the single-instance guard (C7)
/// and passed in here — this function never binds its own port.
pub(crate) fn spawn_tls_server(state: Arc<AppState>, listener: TcpListener) {
    std::thread::spawn(move || {
        loop {
            let config = match server_config_for(&state) {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    // No peers paired yet: the client verifier cannot
                    // be built with an empty root store, and that is
                    // the expected state before the first pairing —
                    // wait quietly instead of logging the same error
                    // every 5 s (v0.3.2). A failure WITH peers is a
                    // real problem and is still logged every time.
                    let has_peers = state
                        .store
                        .load_paired()
                        .map(|p| !p.is_empty())
                        .unwrap_or(true);
                    if has_peers {
                        state.push_log("warn", format!("TLS config failed: {e}"));
                    }
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    continue;
                }
            };
            match accept_tls(&listener, config) {
                Ok(stream) => {
                    let state = state.clone();
                    // Finding 7: cap concurrent connections, and bound
                    // how long a half-open connection can hold a thread.
                    if state.sync_connections.fetch_add(1, Ordering::SeqCst) >= MAX_SYNC_CONNECTIONS
                    {
                        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    }
                    let _ = stream.get_ref().set_read_timeout(Some(SYNC_READ_TIMEOUT));
                    std::thread::spawn(move || {
                        // The reader thread owns the cap decrement when
                        // it spawns; otherwise the count drops here.
                        if !handle_sync_connection(&state, stream) {
                            state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                        }
                    });
                }
                Err(e) => {
                    // Finding 7: don't spin hot on a persistent error
                    // such as EMFILE.
                    state.push_log("warn", format!("TLS accept failed: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    });
}

/// One accepted sync connection. The peer is identified by the
/// certificate fingerprint from the TLS handshake (finding 11), and
/// every envelope's `origin` must match that peer — a paired peer cannot
/// spoof another peer's origin.
///
/// The first envelope is read BEFORE fingerprinting. The TLS
/// handshake only runs on first I/O, so `peer_certificates()` is `None`
/// until then; fingerprinting first dropped every connection.
///
/// Returns true when a reader thread was spawned for this connection.
/// The caller must then NOT decrement the connection cap — the reader
/// does it when the connection ends.
fn handle_sync_connection(
    state: &Arc<AppState>,
    mut stream: macwinsync_core::transport::TlsServerStream,
) -> bool {
    // First envelope drives the TLS handshake. Read it through a
    // FrameReceiver (Round 2, #37): a Hello that arrives segmented,
    // or is interrupted by the 60 s read timeout mid-frame, is
    // restored instead of lost. Idle (nothing in 60 s) still drops
    // the connection, exactly as the old blocking read did on
    // timeout; a frame that never completes is a whole-frame timeout
    // error, also terminal.
    let mut rx = FrameReceiver::new();
    let first = loop {
        match recv_envelope_buffered(&mut stream, &mut rx) {
            Ok(RecvStatus::Envelope(env)) => break env,
            Ok(RecvStatus::Incomplete) => continue,
            Ok(RecvStatus::Idle) | Ok(RecvStatus::Closed) => return false,
            Err(e) => {
                state.push_log(
                    "warn",
                    format!("failed to read Hello on sync connection: {e}"),
                );
                return false;
            }
        }
    };
    let peer_fp = match peer_fingerprint(stream.conn.peer_certificates()) {
        Some(fp) => fp,
        None => return false,
    };
    let peer = match state.paired_by_fingerprint(&peer_fp) {
        Some(p) => p,
        None => {
            state.push_log(
                "warn",
                "sync connection from unpaired fingerprint; dropping".to_string(),
            );
            return false;
        }
    };
    // The first envelope must be Hello from this peer.
    if !valid_hello(&first, &peer.id) {
        state.push_log("warn", format!("bad Hello from {}; dropping", peer.id));
        return false;
    }
    // The authenticated probe closes immediately. Publishing its socket
    // would let the sender drain real clipboard items into a dead stream.
    if first.is_probe_hello() {
        let reply = Envelope::hello_caps(
            &state.identity.id,
            first.seq,
            macwinsync_core::now_ms(),
            macwinsync_core::protocol::CAP_PROBE_ONLY,
        );
        if let Err(e) = macwinsync_core::transport::send_envelope(&mut stream, &reply) {
            state.push_log(
                "debug",
                format!("probe reply to {} failed: {e}", short_id(&peer.id)),
            );
        }
        return false;
    }
    // Capability gating (A1) + activity (B4): learn the peer's
    // file-sync capability from its Hello BEFORE register_conn sends
    // our manifest, and record that the peer is alive right now.
    state.note_peer_hello(&peer.id, &first);
    state.record_activity(&peer.id);
    // Short read timeout before handing the stream to the reader
    // thread (same poll interval as outbound connections, so the
    // sender worker never waits long to write).
    let _ = stream.get_ref().set_read_timeout(Some(READ_POLL_TIMEOUT));
    let _ = stream.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));
    // Move the stream into the shared connection map (first wins) and
    // let the reader thread own all further reads. The sender worker
    // writes to the same connection — one connection, both directions.
    let shared: SharedConn = Arc::new(Mutex::new(Box::new(stream)));
    if !state.register_conn(&peer.id, shared.clone()) {
        // We already have a connection to this peer (usually our own
        // outbound one) — drop the duplicate.
        return false;
    }
    // Hello reply (v0.4, review B1): the dialling side never gets a
    // Hello back otherwise — its reader only learns caps from file
    // or image envelopes, and images have no proactive signal like
    // the manifest. Without this reply, an outbound connection never
    // learns the peer's image capability and images in that
    // direction are dropped by the sender gate until the peer
    // happens to send an image first. A v0.3.4 peer ignores the
    // reply (`_ => {}` in its reader) and masks only the 0x01 bit,
    // so it is safe to send to old peers. Sent directly here (not
    // via the sender worker) so it is the first envelope the
    // dialler's reader sees; the manifest from register_conn
    // follows through the worker.
    {
        let hello = Envelope::hello_caps(
            &state.identity.id,
            0,
            macwinsync_core::now_ms(),
            CAP_FILE_SYNC
                | CAP_CLIPBOARD_IMAGE
                | CAP_HEARTBEAT_ACK
                | macwinsync_core::protocol::CAP_HANDOFF,
        );
        if let Ok(mut guard) = shared.lock() {
            // Timed write (Phase 2, #9): a Hello is a tiny frame, so
            // the adaptive timeout is the 1500 ms floor — the same
            // as the socket timeout set at accept.
            let _ = send_envelope_timed(&mut guard, &hello, None).0;
        }
    }
    spawn_conn_reader(state.clone(), peer.id, shared);
    true
}

/// Applies every envelope the peer sends on this connection — this is
/// what makes a single connection bidirectional: the dialling side no
/// longer has to wait for the peer to dial back. Reuses the same
/// `recv_envelope_buffered` + engine logic the old inbound handler used.
/// Every registered connection — inbound or outbound — has exactly
/// one reader thread, and that thread owns one `sync_connections`
/// decrement when it exits (v0.2.1: the count covers both directions,
/// so the `accepted` flag is gone).
pub(crate) fn spawn_conn_reader(state: Arc<AppState>, peer_id: String, conn: SharedConn) {
    std::thread::spawn(move || {
        // Whether the once-per-connection Unknown-type warning fired.
        let mut handoff = crate::handoff::Receiver::default();
        let mut unknown_warned = false;
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                state.push_log("warn", format!("clipboard unavailable: {e}"));
                state.drop_conn(&peer_id, &conn);
                state.sync_connections.fetch_sub(1, Ordering::SeqCst);
                return;
            }
        };
        // One FrameReceiver per connection (Round 2, #37): it holds
        // the partially-read bytes of the frame in progress, so a
        // read timeout mid-frame no longer discards them and the
        // stream never loses its boundary.
        let mut rx = FrameReceiver::new();
        loop {
            let outcome = {
                let mut guard = lock_or_recover(&conn, "connection", &state.file_logger);
                recv_envelope_buffered(&mut *guard, &mut rx)
            };
            match outcome {
                Ok(RecvStatus::Envelope(env)) => {
                    if env.origin != peer_id {
                        state.push_log("warn", "envelope origin mismatch; dropping".to_string());
                        continue;
                    }
                    // Activity (B4): any envelope proves the peer is
                    // alive right now.
                    state.record_activity(&peer_id);
                    // Capability tracking (A1): a file-type envelope
                    // from a peer that has not advertised caps yet
                    // still proves it speaks file sync. On the
                    // false -> true transition, answer with our
                    // manifest — this is how a v0.2 peer that sent
                    // its manifest first gets ours back.
                    let became_capable = if env.is_file_type() {
                        let mut caps = lock_or_recover(
                            &state.peer_file_caps,
                            "peer_file_caps",
                            &state.file_logger,
                        );
                        let entry = caps.entry(peer_id.clone()).or_default();
                        let before = entry.capable();
                        entry.on_envelope(&env);
                        !before && entry.capable()
                    } else {
                        false
                    };
                    // Image capability (v0.4): an image envelope from
                    // a peer proves it speaks clipboard images even
                    // if its Hello advertised no caps. No manifest
                    // answer is needed for images.
                    if env.is_image_type() {
                        state
                            .peer_image_caps
                            .lock()
                            .unwrap()
                            .entry(peer_id.clone())
                            .or_default()
                            .on_envelope(&env);
                    }
                    // The send happens after the caps lock is released
                    // (never hold two mutexes across a send).
                    if became_capable {
                        state.send_manifest_to(&peer_id);
                    }
                    let now = macwinsync_core::now_ms();
                    // File sync is ignored while paused — the 60 s
                    // manifest cycle re-drives it after resume.
                    let file_blocked =
                        file_envelope_blocked(&env.msg_type, state.pauses().files_paused());
                    match env.msg_type {
                        MessageType::HandoffStart
                        | MessageType::HandoffChunk
                        | MessageType::HandoffEnd
                        | MessageType::HandoffSaved
                        | MessageType::HandoffRejected
                        | MessageType::HandoffCancel => {
                            if let Some(reply) =
                                handoff.handle(&state, &peer_id, &env, &mut clipboard)
                            {
                                let mut guard =
                                    lock_or_recover(&conn, "connection", &state.file_logger);
                                if send_envelope_timed(&mut guard, &reply, None).0.is_err() {
                                    break;
                                }
                            }
                        }
                        MessageType::Hello => {
                            // The peer's Hello reply on a connection we
                            // dialled (v0.4, review B1): this is how
                            // an outbound connection learns the peer's
                            // image capability — the inbound side
                            // answers our Hello with its own caps right
                            // after registering the connection. A probe
                            // Hello carries caps=0, which is a no-op.
                            state.note_peer_hello(&peer_id, &env);
                        }
                        MessageType::ClipboardText | MessageType::ClipboardImage => {
                            let applied =
                                lock_or_recover(&state.engine, "engine", &state.file_logger)
                                    .on_remote(&env, now);
                            if let Some(applied) = applied {
                                match applied {
                                    AppliedClipboard::Text(text) => {
                                        if let Err(e) = clipboard.set_text(&text) {
                                            state.push_log(
                                                "warn",
                                                format!("failed to write received clipboard: {e}"),
                                            );
                                        } else {
                                            state.record_history(HistoryEntry::text(
                                                &text,
                                                HistorySource::Remote,
                                                now,
                                            ));
                                        }
                                        state.record_sync_received(&peer_id);
                                    }
                                    AppliedClipboard::Image(png) => {
                                        // The engine already verified
                                        // base64, size and hash; a
                                        // decode failure here means the
                                        // peer sent non-PNG bytes with
                                        // a correct hash — ignore it.
                                        match decode_png(&png) {
                                            Ok(img) => {
                                                let (width, height) =
                                                    (img.width as u32, img.height as u32);
                                                if let Err(e) = clipboard.set_image(img) {
                                                    state.push_log(
                                                        "warn",
                                                        format!(
                                                            "failed to write received image: {e}"
                                                        ),
                                                    );
                                                } else {
                                                    state.record_history(HistoryEntry::image(
                                                        &png,
                                                        width,
                                                        height,
                                                        HistorySource::Remote,
                                                        now,
                                                    ));
                                                }
                                                state.record_sync_received(&peer_id);
                                            }
                                            Err(e) => {
                                                state.push_log(
                                                    "warn",
                                                    format!(
                                                        "received image is not a valid PNG: {e}"
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // File sync (v0.2). While paused, file
                        // envelopes are ignored — the 60 s manifest
                        // cycle re-drives them after resume.
                        MessageType::FileManifest if !file_blocked => {
                            let files = env.files.clone().unwrap_or_default();
                            // Paged manifests (Round 2, #36): accumulate
                            // the pages and only act once the manifest
                            // is complete — a single page is never
                            // processed as the peer's whole manifest.
                            // A manifest with no page fields is a
                            // complete one-page manifest, as before.
                            let actions = match (env.page, env.pages) {
                                (Some(page), Some(pages)) => lock_or_recover(
                                    &state.file_engine,
                                    "file_engine",
                                    &state.file_logger,
                                )
                                .on_remote_manifest_page(&peer_id, files, page, pages),
                                _ => Some(
                                    lock_or_recover(
                                        &state.file_engine,
                                        "file_engine",
                                        &state.file_logger,
                                    )
                                    .on_remote_manifest(&peer_id, files),
                                ),
                            };
                            let Some(actions) = actions else {
                                // More pages still expected: wait for
                                // the next envelope on this connection.
                                continue;
                            };
                            for action in actions {
                                match action {
                                    RemoteAction::Download(path) => {
                                        // Resume (Phase 2, #10): ask
                                        // from the retained offset
                                        // when a transfer of this
                                        // version was interrupted,
                                        // else from 0.
                                        let resume_from = lock_or_recover(
                                            &state.file_engine,
                                            "file_engine",
                                            &state.file_logger,
                                        )
                                        .resume_offset(&peer_id, &path);
                                        state.send_file_envelope(
                                            &peer_id,
                                            Envelope::file_request(
                                                &state.identity.id,
                                                state.next_file_seq(),
                                                now,
                                                &path,
                                                resume_from,
                                            ),
                                        );
                                    }
                                    RemoteAction::DeleteRemote {
                                        path,
                                        deleted_ms,
                                        target_hash,
                                    } => {
                                        state.send_file_envelope(
                                            &peer_id,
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
                                }
                            }
                        }
                        MessageType::FileRequest if !file_blocked => {
                            // Resume (Phase 2, #10): the requester
                            // carries its already-received offset;
                            // an old peer sends None (0), and the
                            // sender's task rewinds to it (Round 2,
                            // #36) instead of restarting from 0.
                            let resume_from = env.offset.unwrap_or(0);
                            if let Some(path) = &env.path {
                                let entry = lock_or_recover(
                                    &state.file_engine,
                                    "file_engine",
                                    &state.file_logger,
                                )
                                .on_file_request(path);
                                if let Some(entry) = entry {
                                    send_file_to_peer(&state, &peer_id, &entry, Some(resume_from));
                                }
                            }
                        }
                        MessageType::FileMeta if !file_blocked => {
                            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                                (env.path.clone(), env.size, env.hash.clone(), env.mtime_ms)
                            {
                                let entry = FileEntry {
                                    path,
                                    size,
                                    hash,
                                    mtime_ms: mtime,
                                };
                                match lock_or_recover(
                                    &state.file_engine,
                                    "file_engine",
                                    &state.file_logger,
                                )
                                .on_remote_meta(&peer_id, &entry)
                                {
                                    MetaDecision::Start { resume_from } if resume_from > 0 => {
                                        state.progress.lock().unwrap().record(
                                            &peer_id,
                                            true,
                                            &entry,
                                            resume_from,
                                        );
                                        state.push_log(
                                            "info",
                                            format!(
                                                "resuming file {} from {} bytes",
                                                entry.path, resume_from
                                            ),
                                        );
                                    }
                                    MetaDecision::Start { .. } => {
                                        state
                                            .progress
                                            .lock()
                                            .unwrap()
                                            .record(&peer_id, true, &entry, 0);
                                        state.push_log(
                                            "info",
                                            format!("receiving file {}", entry.path),
                                        );
                                    }
                                    MetaDecision::Ignore => {}
                                }
                            }
                        }
                        MessageType::FileChunk if !file_blocked => {
                            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
                            if let (Some(path), Some(offset), Some(data)) =
                                (env.path.clone(), env.offset, env.data.clone())
                            {
                                if let Ok(bytes) = B64.decode(&data) {
                                    if state
                                        .file_engine
                                        .lock()
                                        .unwrap()
                                        .on_remote_chunk(&peer_id, &path, offset, &bytes)
                                        == ChunkDecision::Aborted
                                    {
                                        state.push_log(
                                            "info",
                                            format!("file transfer aborted: {path}"),
                                        );
                                        state
                                            .progress
                                            .lock()
                                            .unwrap()
                                            .finish(&peer_id, true, &path);
                                    } else {
                                        state.progress.lock().unwrap().advance(
                                            &peer_id,
                                            &path,
                                            offset.saturating_add(bytes.len() as u64),
                                        );
                                    }
                                }
                            }
                        }
                        MessageType::FileDone if !file_blocked => {
                            if let (Some(path), Some(size), Some(hash), Some(mtime)) =
                                (env.path.clone(), env.size, env.hash.clone(), env.mtime_ms)
                            {
                                let entry = FileEntry {
                                    path,
                                    size,
                                    hash,
                                    mtime_ms: mtime,
                                };
                                state
                                    .progress
                                    .lock()
                                    .unwrap()
                                    .finish(&peer_id, true, &entry.path);
                                let decision = state
                                    .file_engine
                                    .lock()
                                    .unwrap()
                                    .on_remote_done(&peer_id, &entry);
                                // The file is committed when the
                                // decision says so — acknowledge it
                                // (Round 2, #36), so the sender can
                                // tell "saved by the peer" from merely
                                // "FileDone written".
                                let committed = matches!(
                                    decision,
                                    DoneDecision::Committed
                                        | DoneDecision::CommittedWithConflict { .. }
                                );
                                match decision {
                                    DoneDecision::Committed => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "received file {} from peer {}",
                                                entry.path,
                                                short_id(&peer_id)
                                            ),
                                        );
                                    }
                                    DoneDecision::CommittedWithConflict { conflict_path } => {
                                        // Phase 2, #4: both sides edited
                                        // the file — the remote version
                                        // was applied, ours is kept as
                                        // the conflict file. Warn, not
                                        // info: the user must notice.
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {}: both sides edited it; local version preserved as {}",
                                                entry.path, conflict_path
                                            ),
                                        );
                                    }
                                    DoneDecision::Mismatch => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "file transfer failed hash check: {}",
                                                entry.path
                                            ),
                                        );
                                    }
                                    // Round 2, #42: a commit failure is
                                    // a disk problem, not a hash
                                    // problem — say what failed, at
                                    // warn level, so the user can act
                                    // on it (free space, permissions,
                                    // a locked file) instead of
                                    // re-downloading bytes that were
                                    // fine. The next manifest exchange
                                    // re-drives the transfer.
                                    DoneDecision::CommitFailed { reason } => {
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "could not save received file {}: {}",
                                                entry.path, reason
                                            ),
                                        );
                                    }
                                    // Round 2, #42: superseded, not
                                    // failed — the local copy moved on
                                    // while this transfer was in
                                    // flight. Info, not a failure.
                                    DoneDecision::Stale => {
                                        state.push_log(
                                            "info",
                                            format!(
                                                "ignoring superseded transfer for {}: local copy changed since agreement",
                                                entry.path
                                            ),
                                        );
                                    }
                                    DoneDecision::Unknown => {}
                                }
                                if committed {
                                    // Sent directly on the connection,
                                    // like the Pong: a tiny frame, and
                                    // a failed ack is only a log line —
                                    // the file IS committed here, and
                                    // the sender re-sends it harmlessly
                                    // on the next manifest cycle if it
                                    // never learns it was saved. An old
                                    // peer parses the ack as Unknown
                                    // and ignores it.
                                    let ack = Envelope::file_ack(
                                        &state.identity.id,
                                        state.next_file_seq(),
                                        macwinsync_core::now_ms(),
                                        &entry.path,
                                        &entry.hash,
                                        entry.size,
                                    );
                                    let mut guard =
                                        lock_or_recover(&conn, "connection", &state.file_logger);
                                    if let Err(e) = send_envelope_timed(&mut guard, &ack, None).0 {
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "failed to send FileAck for {} to peer {}: {e}",
                                                entry.path,
                                                short_id(&peer_id)
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        MessageType::FileDelete if !file_blocked => {
                            if let (Some(path), Some(deleted_ms)) = (env.path.clone(), env.mtime_ms)
                            {
                                match state.file_engine.lock().unwrap().on_remote_delete(
                                    &path,
                                    deleted_ms,
                                    env.hash.as_deref(),
                                ) {
                                    DeleteOutcome::Deleted => {
                                        state.push_log("info", format!("deleted file {path}"));
                                    }
                                    DeleteOutcome::ConflictDeleted { conflict_path } => {
                                        // Phase 2, #4: the peer deleted
                                        // a file we had edited — our
                                        // version is kept as the
                                        // conflict file, the delete
                                        // was applied.
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {path}: peer deleted it but we had edited it; local version preserved as {conflict_path}"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::PreserveFailed => {
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file conflict on {path}: could not preserve our edited version (disk error), file kept, delete deferred"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::Stale => {
                                        // Round 2, #32: the peer
                                        // deleted an old version of a
                                        // file we deleted and
                                        // recreated since — the
                                        // delete is stale for the
                                        // current file, which is kept.
                                        state.push_log(
                                            "info",
                                            format!(
                                                "ignored stale delete for {path}: file was recreated after the deleted version"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::DeleteFailed => {
                                        state.push_log(
                                            "warn",
                                            format!(
                                                "file delete deferred for {path}: local file locked or unreadable, will retry on next manifest exchange"
                                            ),
                                        );
                                    }
                                    DeleteOutcome::NotFound => {}
                                }
                            }
                        }
                        MessageType::FileAck => {
                            if let (Some(path), Some(hash)) = (&env.path, &env.hash) {
                                if state.note_file_saved(&peer_id, path, hash) {
                                    state.push_log(
                                        "info",
                                        format!("peer {} saved file {}", short_id(&peer_id), path),
                                    );
                                }
                            }
                        }
                        MessageType::Ping => {
                            // The peer sends heartbeats (Phase 1,
                            // #6): from here on, send-side activity
                            // stops counting toward `connected` for
                            // it — its own Pings are the liveness
                            // signal now.
                            lock_or_recover(
                                &state.peer_sends_heartbeat,
                                "peer_sends_heartbeat",
                                &state.file_logger,
                            )
                            .insert(peer_id.clone());
                            // Answer with a Pong echoing the Ping's
                            // seq — but only when the peer negotiated
                            // heartbeat ACK. A legacy peer parses a
                            // Pong as Unknown and warns once per
                            // connection, and it never expects one.
                            // The write takes the connection lock
                            // (blocking, like the reader's own read
                            // path): the sender worker holds it for
                            // at most WRITE_TIMEOUT per envelope, and
                            // a skipped Pong would count against us
                            // on the peer's missed-heartbeat count.
                            if state.peer_pong_capable(&peer_id) {
                                let pong = Envelope::pong(
                                    &state.identity.id,
                                    env.seq,
                                    macwinsync_core::now_ms(),
                                );
                                let mut guard =
                                    lock_or_recover(&conn, "connection", &state.file_logger);
                                // Timed write (Phase 2, #9): a Pong is
                                // a tiny frame, so the adaptive
                                // timeout is the 1500 ms floor — the
                                // same as before, with no measurement
                                // to feed (the reader has no EWMA).
                                if let Err(e) = send_envelope_timed(&mut guard, &pong, None).0 {
                                    state.push_log(
                                        "warn",
                                        format!(
                                            "failed to send Pong to peer {}: {e}",
                                            short_id(&peer_id)
                                        ),
                                    );
                                    break;
                                }
                            }
                        }
                        MessageType::Pong => {
                            // Heartbeat ACK (Phase 1, #6): learn the
                            // capability and clear the Pings this
                            // Pong answers.
                            state.note_pong(&peer_id, &env);
                        }
                        MessageType::Unknown => {
                            // A newer peer may send types we do not
                            // know yet (A2): ignore, and warn once per
                            // connection so the log is not spammed.
                            if !unknown_warned {
                                unknown_warned = true;
                                state.push_log(
                                    "warn",
                                    format!(
                                        "ignoring unknown envelope type from peer {}",
                                        short_id(&peer_id)
                                    ),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Ok(RecvStatus::Idle) | Ok(RecvStatus::Incomplete) => {
                    // Idle polling, or a frame still arriving with
                    // its partial bytes retained in the receiver
                    // (Round 2, #37): yield the connection mutex to
                    // the sender worker (see `READ_YIELD`). Without
                    // this the reader re-locks before the woken
                    // sender can run and clipboard writes stall for
                    // seconds at a time.
                    std::thread::sleep(READ_YIELD);
                    continue;
                }
                Ok(RecvStatus::Closed) => break, // clean EOF: peer closed the connection
                Err(e) => {
                    // Reset / TLS failure / whole-frame timeout /
                    // protocol error: log why, then drop the
                    // connection (the disconnect itself is already
                    // logged by drop_conn via unmark_peer_live).
                    state.push_log(
                        "warn",
                        format!("sync connection to peer {} closed: {e}", short_id(&peer_id)),
                    );
                    break;
                }
            }
        }
        state.drop_conn(&peer_id, &conn);
        // One decrement per reader thread, both directions (v0.2.1).
        state.sync_connections.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Build a TLS server config from the currently paired peers' certs
/// (persisted as `<peer-id>.pem` by the pairing flow in core).
fn server_config_for(state: &AppState) -> macwinsync_core::Result<rustls::ServerConfig> {
    let pems = state.store.peer_cert_pems()?;
    let pem_refs: Vec<&str> = pems.iter().map(|s| s.as_str()).collect();
    build_server_config(&state.identity, &pem_refs)
}

/// Whether the first envelope on a sync connection is a valid Hello
/// from this peer: it must be a Hello, and its origin must be the
/// peer the TLS fingerprint identified — a paired peer cannot spoof
/// another peer's origin.
fn valid_hello(first: &Envelope, peer_id: &str) -> bool {
    first.msg_type == MessageType::Hello && first.origin == peer_id
}

/// Whether a file-sync envelope is ignored right now: file traffic
/// is dropped while paused; the 60 s manifest cycle re-drives it
/// after resume. Non-file envelopes (clipboard, Hello, heartbeats)
/// always apply.
fn file_envelope_blocked(msg_type: &MessageType, paused: bool) -> bool {
    msg_type.is_file_type() && paused
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_hello_needs_hello_type_and_matching_origin() {
        let hello = Envelope::hello("peer", 0, 0);
        assert!(valid_hello(&hello, "peer"));
        assert!(!valid_hello(&hello, "other"));
        let ping = Envelope::ping("peer", 0, 0);
        assert!(!valid_hello(&ping, "peer"));
    }

    #[test]
    fn file_envelope_blocked_only_when_paused() {
        // Every file-sync type is blocked while paused...
        for msg_type in [
            MessageType::FileManifest,
            MessageType::FileRequest,
            MessageType::FileMeta,
            MessageType::FileChunk,
            MessageType::FileDone,
            MessageType::FileDelete,
        ] {
            assert!(file_envelope_blocked(&msg_type, true));
            assert!(!file_envelope_blocked(&msg_type, false));
        }
        // ...but clipboard, Hello and heartbeats always apply.
        for msg_type in [
            MessageType::Hello,
            MessageType::Ping,
            MessageType::Pong,
            MessageType::ClipboardText,
            MessageType::ClipboardImage,
        ] {
            assert!(!file_envelope_blocked(&msg_type, true));
        }
    }
}
