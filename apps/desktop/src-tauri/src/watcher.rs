//! The clipboard watcher: polls the OS clipboard and feeds the
//! engine; emitted envelopes go to the sender worker thread
//! (finding 3 — the watcher never blocks on a network connect).
//! Also owns the wake detector that spots a sleep between polls
//! (Phase 1, #1).

use crate::discovery::handle_wake;
use crate::logger::lock_or_recover;
use crate::reader::spawn_tls_server;
use crate::sender::spawn_sender_worker;
use crate::state::AppState;
use macwinsync_core::clipboard::{
    encode_png, missed_clipboard_changes, Clipboard, SystemClipboard,
};
use macwinsync_core::history::{HistoryEntry, HistorySource};
use macwinsync_core::protocol::{Envelope, MessageType, MAX_CLIPBOARD_IMAGE_BYTES};
use macwinsync_core::sync::{hash_bytes, hash_text};
use macwinsync_core::wake::{WakeDetector, WAKE_JUMP_THRESHOLD};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Clipboard watcher: watches the OS clipboard and feeds the engine; emitted
/// envelopes go to the sender worker thread (finding 3 — the watcher
/// never blocks on a network connect).
///
/// Phase 3, #15: on macOS/Windows the watcher reads a cheap
/// generation counter (`NSPasteboard.changeCount` /
/// `GetClipboardSequenceNumber`) every 100 ms and only opens the
/// clipboard when the counter moved — no double open, no image
/// memcmp per tick. Linux has no such counter and reads the
/// clipboard every 150 ms instead. A counter jump of more than one
/// means copies happened between ticks that are gone for good
/// (the clipboard holds only the latest); the watcher logs how
/// many. A superseded-but-observed copy is flushed by the engine
/// instead of dropped, so rapid successive copies both get sent.
pub(crate) fn spawn_sync_loop(
    state: Arc<AppState>,
    file_rx: std::sync::mpsc::Receiver<(String, Envelope)>,
    file_task_rx: std::sync::mpsc::Receiver<crate::sender::FileTransferRequest>,
    sync_listener: TcpListener,
) {
    let (tx, rx) = std::sync::mpsc::channel::<Envelope>();
    *lock_or_recover(&state.send_tx, "send_tx", &state.file_logger) = Some(tx.clone());
    spawn_sender_worker(state.clone(), rx, file_rx, file_task_rx);
    // Phase 3, #11: resend the last clipboard item that was queued
    // when a previous run ended (an offline queue used to vanish on
    // restart). Queued before the watcher starts, so it goes out
    // ahead of any fresh copy. The peer dedups it by hash /
    // last-write-wins if it already received it, and the worker
    // clears the file once no outbox still holds it.
    //
    // Round 2, #39: when offline recovery is off, a stored pending
    // item is discarded, not re-sent — and the file is removed so a
    // later re-enable does not resurrect a stale copy.
    if !state
        .store
        .load_settings()
        .unwrap_or_default()
        .offline_clipboard_recovery
    {
        if let Err(e) = state.store.clear_pending_clipboard() {
            state.push_log("warn", format!("failed to discard pending clipboard: {e}"));
        }
    } else if let Some(env) = state.store.load_pending_clipboard() {
        if matches!(
            env.msg_type,
            MessageType::ClipboardText | MessageType::ClipboardImage
        ) {
            state.push_log(
                "info",
                "resending last undelivered clipboard item from previous run".to_string(),
            );
            let _ = tx.send(env);
        }
    }
    // The watcher thread gets its own Arc clone: the closure moves
    // what it captures, and `state` is still needed below for the
    // TLS server (clippy E0382 in CI #39 otherwise).
    let streamed = crate::streamed::worker(state.clone());
    let watcher_state = state.clone();
    std::thread::spawn(move || {
        let mut clipboard = match SystemClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                watcher_state.push_log("warn", format!("clipboard unavailable: {e}"));
                return;
            }
        };
        let mut last_text: Option<String> = None;
        // Last image seen, raw RGBA (v0.4). Change detection compares
        // the raw pixels (a memcmp, ~1 ms for a 1080p image) — PNG
        // encoding every tick just to detect "no change" would burn
        // a CPU core. Only a changed image is PNG-encoded, and only
        // once per copy.
        let mut last_image: Option<arboard::ImageData<'static>> = None;
        // Wake detector (Phase 1, #1): this loop sleeps ~100 ms per
        // pass, so a gap far past that means the machine slept —
        // the wake recovery runs on the spot. See `wake.rs` for why
        // this is a clock jump and not a `RunEvent`.
        let mut wake_detector = WakeDetector::new(WAKE_JUMP_THRESHOLD);
        // Phase 3, #15: probe once for a cheap generation counter.
        // With one (macOS/Windows) the tick is 100 ms and the
        // clipboard is only opened when the counter moved; without
        // one (Linux) the tick is 150 ms and the clipboard is read
        // every tick, as before.
        let mut last_count = clipboard.change_count().ok().flatten();
        let tick_ms = if last_count.is_some() { 100 } else { 150 };
        // The first tick always reads the clipboard, like the old
        // 300 ms poll did: the baseline starts empty, so content
        // already on the clipboard at startup is sent as a fresh
        // copy. Without this the counter skip would silently drop
        // the startup sync (a copy made while the app was down).
        let mut first_tick = true;
        // Send one envelope to the sender worker. False when the
        // worker is gone — the caller then stops the watcher.
        let send_envelope = |env: Envelope| -> bool {
            if tx.send(env).is_err() {
                watcher_state.push_log(
                    "warn",
                    "sender worker is gone; clipboard sync stopped".to_string(),
                );
                return false;
            }
            true
        };
        loop {
            std::thread::sleep(std::time::Duration::from_millis(tick_ms));
            if let Some(slept) = wake_detector.tick() {
                handle_wake(&watcher_state, slept);
            }
            // Consume the wake re-baseline flag and the pause state
            // up front: both need a clipboard read when set, even
            // on a tick where the counter did not move.
            let rebaseline = watcher_state
                .rebaseline_clipboard
                .swap(false, Ordering::SeqCst);
            let paused = watcher_state.is_paused();
            // Counter check (Phase 3, #15): when the platform
            // counter has not moved, nothing on the clipboard
            // changed — skip both reads entirely. When it moved by
            // more than one, the copies in between are gone (the
            // clipboard holds only the latest); count them so the
            // loss is visible in the log below. The check runs on
            // the first tick too, so a copy made between the probe
            // above and the first read is still counted — only the
            // skip is disabled there (see `first_tick`).
            let mut missed: u64 = 0;
            let mut counter_changed = true;
            if let Some(prev) = last_count {
                match clipboard.change_count() {
                    Ok(Some(cur)) if cur == prev && !first_tick => counter_changed = false,
                    Ok(Some(cur)) => {
                        missed = missed_clipboard_changes(prev, cur);
                        last_count = Some(cur);
                    }
                    Ok(None) => {
                        // Counter unsupported after all: read every tick.
                        last_count = None;
                    }
                    Err(_) => {
                        // Transient failure: read the clipboard this tick.
                    }
                }
            }
            let startup = first_tick;
            first_tick = false;
            if !counter_changed && !rebaseline && !paused {
                // No change — but a pending envelope's debounce may
                // have expired, so still poll the engine.
                let env = {
                    let now = macwinsync_core::now_ms();
                    lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                        .poll(now)
                };
                if let Some(env) = env {
                    if !send_envelope(env) {
                        return;
                    }
                }
                continue;
            }
            // Never treat a Finder/Explorer selection as text or expose
            // the local absolute paths that some apps also put on the clipboard.
            if let Some(paths) = clipboard.files() {
                if !startup
                    && !rebaseline
                    && !paused
                    && counter_changed
                    && last_count.is_some()
                    && crate::streamed::files(&watcher_state, &streamed, paths.clone()).is_none()
                {
                    crate::handoff::suggest(watcher_state.clone(), paths, true);
                }
                last_text = None;
                last_image = None;
                continue;
            }
            let current_text = clipboard.get_text().ok().flatten();
            let current_image = clipboard.get_image().ok().flatten();
            if rebaseline {
                // Phase 1, #1: just woke — take the post-wake
                // clipboard as the baseline without sending it, so
                // pre-sleep content is not re-sent as a fresh copy.
                last_text = current_text;
                last_image = current_image;
                continue;
            }
            if paused {
                // While paused, track the clipboard so a copy made during
                // the pause is not retroactively sent on resume.
                last_text = current_text;
                last_image = current_image;
                continue;
            }
            // Which half of the clipboard changed? A copy can carry
            // both text and an image (e.g. an image copied from a web
            // page brings its alt text / URL as text). The image is
            // what the user copied, so when both changed in the same
            // poll the image wins and the text is only baselined —
            // sending both would make the peer apply one and then the
            // other, ending with whichever arrived last.
            let image_changed = match (&current_image, &last_image) {
                (None, None) => false,
                (Some(_), None) | (None, Some(_)) => true,
                (Some(a), Some(b)) => {
                    a.width != b.width
                        || a.height != b.height
                        || a.bytes.as_ref() != b.bytes.as_ref()
                }
            };
            let text_changed = current_text != last_text;
            let image_arrived = image_changed && current_image.is_some();
            let now = macwinsync_core::now_ms();
            // True when a genuine new local copy was fed to the
            // engine this tick (Phase 3, #15): gates the
            // missed-copies warning below, so a counter jump caused
            // by our own remote apply (an echo) is not reported as
            // a lost copy.
            let mut fed_new = false;
            // True once the image copy is actually queued for sync
            // (or is an echo the peer already has). Only then is the
            // text that came with the copy baselined — when the image
            // is oversize or fails to encode, the text falls through
            // to the text branch below and still syncs (review S4).
            let mut image_queued = false;
            if image_arrived {
                // Safe: image_arrived implies current_image is Some.
                let img = current_image.as_ref().unwrap();
                let (width, height) = (img.width as u32, img.height as u32);
                match encode_png(img) {
                    Ok(png) => {
                        if png.len() > crate::streamed::MAX_PNG
                            || img.width.saturating_mul(img.height) as u64
                                > macwinsync_core::clipboard::MAX_CLIPBOARD_IMAGE_PIXELS
                        {
                            // Log once per oversized copy (the hash only
                            // changes on a new copy, so this does not
                            // spam every tick while it sits there).
                            watcher_state.push_log(
                                "warn",
                                format!(
                                    "image too large to sync ({} KB, max {} KB); stays local, text still syncs",
                                    png.len() / 1024,
                                    crate::streamed::MAX_PNG / 1024
                                ),
                            );
                        } else if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                            if !startup {
                                crate::streamed::image(&watcher_state, &streamed, png);
                            }
                            image_queued = true;
                        } else {
                            let hash = hash_bytes(&png);
                            if !lock_or_recover(
                                &watcher_state.engine,
                                "engine",
                                &watcher_state.file_logger,
                            )
                            .is_known(&hash, now)
                            {
                                // Phase 3, #15: a superseded pending
                                // copy comes back here — send it now,
                                // before the newer copy's envelope
                                // below, so both reach the peer.
                                let flushed = watcher_state
                                    .engine
                                    .lock()
                                    .unwrap()
                                    .on_local_image(&png, now);
                                if let Some(env) = flushed {
                                    if !send_envelope(env) {
                                        return;
                                    }
                                }
                                fed_new = true;
                                watcher_state.record_history(HistoryEntry::image(
                                    &png,
                                    width,
                                    height,
                                    HistorySource::Local,
                                    now,
                                ));
                            }
                            image_queued = true;
                        }
                    }
                    Err(e) => {
                        watcher_state.push_log("warn", format!("PNG encode failed: {e}"));
                    }
                }
                if image_queued {
                    // The text that came with this image copy is part
                    // of the same copy — baseline it, do not send it.
                    last_text = current_text.clone();
                }
            }
            if text_changed && !image_queued {
                if let Some(text) = &current_text {
                    let hash = hash_text(text);
                    if !lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                        .is_known(&hash, now)
                    {
                        // Phase 3, #15: send a superseded pending
                        // copy now (see the image branch above).
                        let flushed = watcher_state
                            .engine
                            .lock()
                            .unwrap()
                            .on_local_clipboard(text, now);
                        if let Some(env) = flushed {
                            if !send_envelope(env) {
                                return;
                            }
                        }
                        fed_new = true;
                        watcher_state.record_history(HistoryEntry::text(
                            text,
                            HistorySource::Local,
                            now,
                        ));
                    }
                }
                last_text = current_text.clone();
            }
            if image_changed {
                last_image = current_image;
            }
            // Phase 3, #15: the counter moved more than once between
            // ticks, and the latest change was a genuine new local
            // copy — so intermediate copies were never seen. The
            // clipboard holds only the latest; the loss is logged,
            // not silent.
            if fed_new && missed > 0 {
                watcher_state.push_log(
                    "warn",
                    format!(
                        "clipboard changed {} times since last check; only the latest could be synced ({} intermediate {} missed)",
                        missed + 1,
                        missed,
                        if missed == 1 { "copy was" } else { "copies were" }
                    ),
                );
            }
            let env = {
                let now = macwinsync_core::now_ms();
                lock_or_recover(&watcher_state.engine, "engine", &watcher_state.file_logger)
                    .poll(now)
            };
            if let Some(env) = env {
                if !send_envelope(env) {
                    return;
                }
            }
        }
    });
    spawn_tls_server(state, sync_listener);
}
