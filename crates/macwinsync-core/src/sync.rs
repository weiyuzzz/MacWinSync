//! Clipboard sync engine: loop prevention, debounce, last-write-wins.
//!
//! The engine is pure logic — it never touches the OS clipboard. The
//! desktop app feeds it local clipboard changes and applies the content
//! it returns from `on_remote`. That makes the tricky parts (echo loops,
//! simultaneous copies) unit-testable.
//!
//! v0.4: text and images share one engine. The clipboard holds one
//! thing at a time, so one seen-set, one last-write-wins watermark and
//! one pending slot cover both kinds; only the payload differs.

use crate::protocol::{Envelope, MessageType, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// SHA-256 hex of clipboard text. Used for loop prevention.
pub fn hash_text(text: &str) -> String {
    hash_bytes(text.as_bytes())
}

/// SHA-256 hex of arbitrary clipboard bytes (PNG image bytes, v0.4).
/// Used for loop prevention and change detection, same as text.
pub fn hash_bytes(bytes: &[u8]) -> String {
    crate::device::hex_encode(&Sha256::digest(bytes))
}

/// Debounce window for local clipboard changes.
pub const DEBOUNCE_MS: u64 = 150;
/// How long a seen hash suppresses re-application.
pub const SEEN_TTL_MS: u64 = 10 * 60 * 1000;
const MAX_SEEN: usize = 128;

/// What a remote envelope asked us to put on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppliedClipboard {
    Text(String),
    /// Raw PNG bytes (the wire format); the caller decodes them.
    Image(Vec<u8>),
}

/// A local clipboard payload waiting out the debounce window.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardPayload {
    Text(String),
    Image(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    None,
    Waiting {
        payload: ClipboardPayload,
        ready_at_ms: u64,
        /// Set by `replay_*`: a history re-copy the user explicitly
        /// asked to send again. A forced entry skips the seen-set
        /// re-check in `poll` — the hash is in the seen-set precisely
        /// because this content was copied or applied before.
        force: bool,
    },
}

/// Pure sync state machine for one device.
pub struct SyncEngine {
    self_id: String,
    paused: bool,
    seq: u64,
    /// (hash, first-seen ms), bounded; suppresses echo loops.
    /// Holds text hashes and PNG-byte hashes side by side — a text
    /// and an image can never collide in practice (different bytes).
    seen: VecDeque<(String, u64)>,
    /// Last applied remote content, for last-write-wins ordering.
    last_applied: Option<(u64, String)>,
    /// Last payload we sent, so we do not re-send our own copy.
    last_sent_hash: Option<String>,
    pending: Pending,
}

impl SyncEngine {
    pub fn new(self_id: &str) -> Self {
        Self {
            self_id: self_id.to_string(),
            paused: false,
            seq: 0,
            seen: VecDeque::new(),
            last_applied: None,
            last_sent_hash: None,
            pending: Pending::None,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
        // Changes made while paused are not retroactively sent.
        self.pending = Pending::None;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// True when this payload hash is in the seen-set — the watcher
    /// uses it to tell a local copy apart from the echo of a remote
    /// apply (the echo must not be recorded in history as a new
    /// local copy, and `on_local_*` already ignores it).
    pub fn is_known(&self, hash: &str, now_ms: u64) -> bool {
        self.seen_contains(hash, now_ms)
    }

    /// Called when the OS clipboard changes locally (text). Returns
    /// the previously pending envelope, if a newer change superseded
    /// it before its debounce window expired (Phase 3, #15): the
    /// caller must send it now, or the earlier copy is lost. A
    /// superseded pending entry is never silently dropped — the
    /// clipboard still ends with the latest copy (last-write-wins),
    /// but every copy the watcher actually observed gets sent.
    /// Returns nothing immediately otherwise (debounce); call `poll`
    /// after the debounce window to get the envelope to send, if any.
    pub fn on_local_clipboard(&mut self, text: &str, now_ms: u64) -> Option<Envelope> {
        if self.paused {
            return None;
        }
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None; // too large to sync; stays local, documented
        }
        let hash = hash_text(text);
        // Echo of a payload we just applied from the peer: ignore.
        if self.seen_contains(&hash, now_ms) {
            return None;
        }
        if self.last_sent_hash.as_deref() == Some(hash.as_str()) {
            return None;
        }
        self.set_pending(ClipboardPayload::Text(text.to_string()), now_ms, false)
    }

    /// Called when the OS clipboard changes locally (image, raw PNG
    /// bytes). Same debounce/echo rules as text. Oversize images are
    /// dropped silently here — the watcher already logged them.
    /// Like `on_local_clipboard`, returns a superseded pending
    /// envelope the caller must send (Phase 3, #15).
    pub fn on_local_image(&mut self, png: &[u8], now_ms: u64) -> Option<Envelope> {
        if self.paused {
            return None;
        }
        if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return None; // too large to sync; stays local, documented
        }
        let hash = hash_bytes(png);
        if self.seen_contains(&hash, now_ms) {
            return None;
        }
        if self.last_sent_hash.as_deref() == Some(hash.as_str()) {
            return None;
        }
        self.set_pending(ClipboardPayload::Image(png.to_vec()), now_ms, false)
    }

    /// Install a new pending entry, flushing (emitting) any entry
    /// still waiting first. The flushed envelope is the copy the
    /// user made before this one — it is final now that a newer
    /// copy exists, so it goes out immediately instead of waiting
    /// for a debounce window that a newer change already ended.
    /// The flush goes through the same seen-set re-check as `poll`,
    /// so a pending entry that turned out to be an echo while
    /// waiting is dropped, not sent.
    fn set_pending(
        &mut self,
        payload: ClipboardPayload,
        now_ms: u64,
        force: bool,
    ) -> Option<Envelope> {
        let flushed = self.emit_pending(now_ms);
        self.pending = Pending::Waiting {
            payload,
            ready_at_ms: now_ms + DEBOUNCE_MS,
            force,
        };
        flushed
    }

    /// Re-send a history entry the user explicitly re-copied. Bypasses
    /// the seen-set and last-sent checks — the hash is in the seen-set
    /// exactly because this content was copied or applied before —
    /// but still respects pause and the size cap. No debounce delay:
    /// the user asked for it now. Like the `on_local_*` calls,
    /// returns a superseded pending envelope the caller must send
    /// (Phase 3, #15).
    pub fn replay_text(&mut self, text: &str, now_ms: u64) -> Option<Envelope> {
        if self.paused || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        let flushed = self.emit_pending(now_ms);
        self.pending = Pending::Waiting {
            payload: ClipboardPayload::Text(text.to_string()),
            ready_at_ms: now_ms,
            force: true,
        };
        flushed
    }

    /// Like `replay_text`, for a history image entry (raw PNG bytes).
    pub fn replay_image(&mut self, png: &[u8], now_ms: u64) -> Option<Envelope> {
        if self.paused || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return None;
        }
        let flushed = self.emit_pending(now_ms);
        self.pending = Pending::Waiting {
            payload: ClipboardPayload::Image(png.to_vec()),
            ready_at_ms: now_ms,
            force: true,
        };
        flushed
    }

    /// Emit the pending local change once the debounce window has passed.
    /// Returns the envelope to send, or None.
    pub fn poll(&mut self, now_ms: u64) -> Option<Envelope> {
        if self.paused {
            return None;
        }
        let ready_at = match &self.pending {
            Pending::Waiting { ready_at_ms, .. } => *ready_at_ms,
            Pending::None => return None,
        };
        if now_ms < ready_at {
            return None;
        }
        self.emit_pending(now_ms)
    }

    /// Take the pending entry and turn it into an envelope, applying
    /// the same seen-set re-check `poll` always did. Used by `poll`
    /// (after the debounce check) and by `set_pending` / `replay_*`
    /// to flush a superseded entry early (Phase 3, #15).
    fn emit_pending(&mut self, now_ms: u64) -> Option<Envelope> {
        let (payload, force) = match &self.pending {
            Pending::Waiting { payload, force, .. } => (payload.clone(), *force),
            Pending::None => return None,
        };
        self.pending = Pending::None;
        let hash = match &payload {
            ClipboardPayload::Text(t) => hash_text(t),
            ClipboardPayload::Image(p) => hash_bytes(p),
        };
        // Re-check: it may have become an echo while waiting — unless
        // this is a forced replay, which exists precisely to re-send
        // a hash that is already in the seen-set.
        if !force && self.seen_contains(&hash, now_ms) {
            return None;
        }
        self.seq += 1;
        self.last_sent_hash = Some(hash.clone());
        self.remember(&hash, now_ms);
        // Last-write-wins watermark (finding 2): a local send counts as
        // our latest write, so a stale remote copy with an older
        // timestamp must not overwrite it afterwards.
        self.last_applied = Some((now_ms, self.self_id.clone()));
        Some(match payload {
            ClipboardPayload::Text(text) => {
                Envelope::clipboard_text(&self.self_id, self.seq, now_ms, &text)
            }
            ClipboardPayload::Image(png) => {
                Envelope::clipboard_image(&self.self_id, self.seq, now_ms, &png)
            }
        })
    }

    /// Large PNGs and synced-file references travel on their own stream.
    /// Keep them out of the offline queue, but share the echo and ordering rules.
    pub fn accept_streamed(&mut self, hash: &str, origin: &str, timestamp: u64, now: u64) -> bool {
        if self.paused || self.seen_contains(hash, now) {
            return false;
        }
        if origin == self.self_id {
            // The new copy supersedes anything still being debounced.
            self.pending = Pending::None;
            self.last_sent_hash = Some(hash.to_owned());
        } else if self.pending != Pending::None
            || self
                .last_applied
                .as_ref()
                .is_some_and(|(ts, id)| (timestamp, origin) <= (*ts, id.as_str()))
        {
            return false;
        }
        self.remember(hash, now);
        self.last_applied = Some((timestamp, origin.into()));
        true
    }

    /// Called with an envelope received from a peer. Returns the
    /// content to write to the local clipboard, or None if it must be
    /// ignored.
    pub fn on_remote(&mut self, env: &Envelope, now_ms: u64) -> Option<AppliedClipboard> {
        if self.paused {
            return None;
        }
        if env.origin == self.self_id {
            return None; // our own message bounced back
        }
        let (payload, hash) = match env.msg_type {
            MessageType::ClipboardText => {
                let text = env.text.as_ref()?;
                if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                    return None;
                }
                // Always recompute the hash (finding 16): never trust
                // the hash the peer put in the envelope — a wrong hash
                // would mis-record the seen-set and cause an echo
                // re-send.
                let hash = hash_text(text);
                (AppliedClipboard::Text(text.clone()), hash)
            }
            MessageType::ClipboardImage => {
                let png = self.decode_image_envelope(env)?;
                let hash = hash_bytes(&png);
                (AppliedClipboard::Image(png), hash)
            }
            _ => return None,
        };
        if self.seen_contains(&hash, now_ms) {
            return None; // echo / duplicate
        }
        // Last-write-wins: only apply if (ts, origin) is strictly newer
        // than the last applied remote content.
        if let Some((last_ts, last_origin)) = &self.last_applied {
            if (env.ts_ms, env.origin.clone()) <= (*last_ts, last_origin.clone()) {
                return None;
            }
        }
        self.remember(&hash, now_ms);
        self.last_applied = Some((env.ts_ms, env.origin.clone()));
        Some(payload)
    }

    /// Validate an incoming image envelope and return its PNG bytes:
    /// base64 must decode, the bytes must start with the PNG magic
    /// (review S2 — a hash-correct non-PNG payload must be rejected
    /// here, before `remember()` poisons the seen-set and the LWW
    /// watermark for content the reader can never apply), the size
    /// field must match the decoded length, the PNG must be within
    /// the cap, and the recomputed SHA-256 must match the envelope's
    /// hash (finding 16 — never trust the peer's hash). Any failure
    /// means the envelope is ignored, not applied.
    fn decode_image_envelope(&self, env: &Envelope) -> Option<Vec<u8>> {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        let b64 = env.data.as_ref()?;
        let png = B64.decode(b64).ok()?;
        if !crate::clipboard::is_png(&png) {
            return None;
        }
        if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return None;
        }
        if env.size != Some(png.len() as u64) {
            return None;
        }
        let hash = hash_bytes(&png);
        if env.hash.as_deref() != Some(hash.as_str()) {
            return None;
        }
        Some(png)
    }

    fn seen_contains(&self, hash: &str, now_ms: u64) -> bool {
        self.seen
            .iter()
            .any(|(h, t)| h == hash && now_ms.saturating_sub(*t) <= SEEN_TTL_MS)
    }

    fn remember(&mut self, hash: &str, now_ms: u64) {
        self.seen
            .retain(|(_, t)| now_ms.saturating_sub(*t) <= SEEN_TTL_MS);
        self.seen.push_back((hash.to_string(), now_ms));
        while self.seen.len() > MAX_SEEN {
            self.seen.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MessageType;

    #[test]
    fn streamed_clipboard_respects_newer_copy_and_pause() {
        let mut e = engine();
        assert!(e.accept_streamed("abc", "device-b", 10, 12));
        assert!(!e.accept_streamed("abc", "device-a", 14, 14));
        assert!(!e.accept_streamed("xyz", "device-b", 9, 15));
        e.on_local_clipboard("new", 20);
        assert!(!e.accept_streamed("xyz", "device-b", 19, 21));
        e.pause();
        assert!(!e.accept_streamed("xyz", "device-b", 22, 22));
    }

    fn engine() -> SyncEngine {
        SyncEngine::new("device-a")
    }

    fn png_bytes() -> Vec<u8> {
        // Smallest valid-looking payload for envelope tests: the real
        // 8-byte PNG signature, so the engine's PNG-magic check
        // (review S2) accepts it. The engine only hashes and base64s
        // it, it never decodes PNG.
        vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
    }

    #[test]
    fn local_change_emitted_after_debounce() {
        let mut e = engine();
        e.on_local_clipboard("hello", 1000);
        assert!(e.poll(1000 + DEBOUNCE_MS - 1).is_none());
        let env = e.poll(1000 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(env.msg_type, MessageType::ClipboardText);
        assert_eq!(env.text.as_deref(), Some("hello"));
        assert_eq!(env.origin, "device-a");
    }

    #[test]
    fn remote_text_applied_once_then_suppressed_as_echo() {
        let mut e = engine();
        let env = Envelope::clipboard_text("device-b", 1, 2000, "from-b");
        assert_eq!(
            e.on_remote(&env, 2000),
            Some(AppliedClipboard::Text("from-b".to_string()))
        );
        // Same text again (duplicate / echo) is ignored.
        assert!(e.on_remote(&env, 2100).is_none());
        // And the local watcher seeing that same text does not re-send it.
        e.on_local_clipboard("from-b", 2100);
        assert!(e.poll(2100 + DEBOUNCE_MS).is_none());
    }

    #[test]
    fn own_origin_is_ignored() {
        let mut e = engine();
        let env = Envelope::clipboard_text("device-a", 1, 2000, "mine");
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn last_write_wins_on_simultaneous_copy() {
        let mut e = engine();
        let newer = Envelope::clipboard_text("device-b", 1, 3000, "newer");
        let older = Envelope::clipboard_text("device-c", 1, 2000, "older");
        assert!(e.on_remote(&newer, 3000).is_some());
        assert!(e.on_remote(&older, 3100).is_none());
    }

    #[test]
    fn local_send_watermarks_last_write_wins() {
        // Finding 2 regression: A copies "X" at ts=1000 (local send);
        // a remote copy "Y" stamped ts=500 (skewed clock) must not
        // overwrite it afterwards.
        let mut e = engine();
        e.on_local_clipboard("X", 1000);
        let env = e.poll(1000 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(env.text.as_deref(), Some("X"));
        let stale = Envelope::clipboard_text("device-b", 1, 500, "Y");
        assert!(e.on_remote(&stale, 2000).is_none());
        // A newer remote copy still applies.
        let newer = Envelope::clipboard_text("device-b", 2, 3000, "Z");
        assert_eq!(
            e.on_remote(&newer, 3000),
            Some(AppliedClipboard::Text("Z".to_string()))
        );
    }

    #[test]
    fn mismatched_envelope_hash_is_recomputed() {
        // Finding 16: a peer-sent hash must not poison the seen-set.
        let mut e = engine();
        let mut env = Envelope::clipboard_text("device-b", 1, 2000, "real");
        env.hash = Some("deadbeef".to_string());
        assert_eq!(
            e.on_remote(&env, 2000),
            Some(AppliedClipboard::Text("real".to_string()))
        );
        // The local watcher seeing "real" afterwards must not re-send it.
        e.on_local_clipboard("real", 2100);
        assert!(e.poll(2100 + DEBOUNCE_MS).is_none());
    }

    #[test]
    fn oversize_remote_text_is_ignored() {
        let mut e = engine();
        let big = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        let env = Envelope::clipboard_text("device-b", 1, 2000, &big);
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn pause_blocks_send_and_apply() {
        let mut e = engine();
        e.pause();
        e.on_local_clipboard("x", 1000);
        assert!(e.poll(2000).is_none());
        let env = Envelope::clipboard_text("device-b", 1, 2000, "y");
        assert!(e.on_remote(&env, 2000).is_none());
        e.resume();
        // Changes made while paused are not retroactively sent.
        assert!(e.poll(3000).is_none());
    }

    #[test]
    fn oversize_text_is_not_synced() {
        let mut e = engine();
        let big = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        e.on_local_clipboard(&big, 1000);
        assert!(e.poll(2000).is_none());
    }

    #[test]
    fn rapid_retype_sends_both_copies_in_order() {
        // Phase 3, #15: a second copy no longer silently drops the
        // first. The first copy is flushed the moment the second
        // arrives, so both reach the peer in order — the clipboard
        // still ends with the latest (last-write-wins), but the
        // intermediate copy is delivered too.
        let mut e = engine();
        let flushed = e.on_local_clipboard("first", 1000);
        assert!(flushed.is_none());
        let flushed = e.on_local_clipboard("second", 1100);
        let first = flushed.expect("first copy must be flushed, not dropped");
        assert_eq!(first.text.as_deref(), Some("first"));
        let env = e.poll(1100 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(env.text.as_deref(), Some("second"));
    }

    #[test]
    fn flush_skips_pending_that_became_an_echo() {
        // The flush goes through the same seen-set re-check as poll:
        // a pending copy the peer has since applied is an echo and
        // must not be re-sent just because a newer copy arrived.
        let mut e = engine();
        e.on_local_clipboard("x", 1000);
        let env = Envelope::clipboard_text("device-b", 1, 1100, "x");
        assert!(e.on_remote(&env, 1100).is_some());
        let flushed = e.on_local_clipboard("y", 1200);
        assert!(flushed.is_none(), "echo must not be flushed");
        let out = e.poll(1200 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(out.text.as_deref(), Some("y"));
    }

    #[test]
    fn replay_flushes_pending_copy() {
        // A history re-copy must not drop an unsent user copy that
        // was still waiting out its debounce window either.
        let mut e = engine();
        e.on_local_clipboard("fresh", 1000);
        let flushed = e.replay_text("old", 1100);
        let first = flushed.expect("pending copy must be flushed");
        assert_eq!(first.text.as_deref(), Some("fresh"));
        let out = e.poll(1100).expect("replay emits immediately");
        assert_eq!(out.text.as_deref(), Some("old"));
    }

    #[test]
    fn rapid_image_retype_sends_both() {
        // Same flush rule for images: the first image is flushed
        // when the second copy arrives.
        let mut e = engine();
        let png1 = png_bytes();
        let mut png2 = png_bytes();
        png2.push(0);
        e.on_local_image(&png1, 1000);
        let flushed = e.on_local_image(&png2, 1100);
        let first = flushed.expect("first image must be flushed");
        assert_eq!(first.msg_type, MessageType::ClipboardImage);
        let out = e.poll(1100 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(out.msg_type, MessageType::ClipboardImage);
        assert_ne!(out.hash, first.hash);
    }

    #[test]
    fn local_image_emitted_after_debounce() {
        let mut e = engine();
        let png = png_bytes();
        e.on_local_image(&png, 1000);
        assert!(e.poll(1000 + DEBOUNCE_MS - 1).is_none());
        let env = e.poll(1000 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(env.msg_type, MessageType::ClipboardImage);
        assert_eq!(env.size, Some(png.len() as u64));
        assert_eq!(env.hash.as_deref(), Some(hash_bytes(&png).as_str()));
    }

    #[test]
    fn remote_image_applied_once_then_suppressed_as_echo() {
        let mut e = engine();
        let png = png_bytes();
        let env = Envelope::clipboard_image("device-b", 1, 2000, &png);
        assert_eq!(
            e.on_remote(&env, 2000),
            Some(AppliedClipboard::Image(png.clone()))
        );
        // Duplicate is ignored, and the watcher seeing the same image
        // locally does not re-send it.
        assert!(e.on_remote(&env, 2100).is_none());
        e.on_local_image(&png, 2100);
        assert!(e.poll(2100 + DEBOUNCE_MS).is_none());
    }

    #[test]
    fn remote_image_with_bad_hash_is_ignored() {
        let mut e = engine();
        let png = png_bytes();
        let mut env = Envelope::clipboard_image("device-b", 1, 2000, &png);
        env.hash = Some("deadbeef".to_string());
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn remote_image_with_wrong_size_is_ignored() {
        let mut e = engine();
        let png = png_bytes();
        let mut env = Envelope::clipboard_image("device-b", 1, 2000, &png);
        env.size = Some(999);
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn remote_image_with_bad_base64_is_ignored() {
        let mut e = engine();
        let png = png_bytes();
        let mut env = Envelope::clipboard_image("device-b", 1, 2000, &png);
        env.data = Some("!!!not-base64!!!".to_string());
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn hash_correct_non_png_image_is_rejected_without_poisoning() {
        // Review S2: a hash-correct non-PNG payload must be rejected
        // in decode_image_envelope, before remember() poisons the
        // seen-set and the LWW watermark.
        let mut e = engine();
        let fake = b"not a png at all, but hashed correctly".to_vec();
        let env = Envelope::clipboard_image("device-b", 1, 3000, &fake);
        assert!(e.on_remote(&env, 3000).is_none());
        // The rejected payload's hash was not remembered...
        assert!(!e.is_known(&hash_bytes(&fake), 3100));
        // ...and the watermark did not advance, so an older
        // legitimate image still applies.
        let png = png_bytes();
        let older = Envelope::clipboard_image("device-b", 2, 2000, &png);
        assert!(e.on_remote(&older, 3100).is_some());
    }

    #[test]
    fn oversize_image_is_not_synced() {
        let mut e = engine();
        let big = vec![0u8; MAX_CLIPBOARD_IMAGE_BYTES + 1];
        e.on_local_image(&big, 1000);
        assert!(e.poll(2000).is_none());
        // And an oversize image envelope from a peer is ignored too.
        let env = Envelope::clipboard_image("device-b", 1, 2000, &big);
        assert!(e.on_remote(&env, 2000).is_none());
    }

    #[test]
    fn image_and_text_share_last_write_wins() {
        // One clipboard, one watermark: a newer image must not be
        // overwritten by a stale text, and vice versa.
        let mut e = engine();
        let png = png_bytes();
        let img = Envelope::clipboard_image("device-b", 1, 3000, &png);
        assert!(e.on_remote(&img, 3000).is_some());
        let stale = Envelope::clipboard_text("device-c", 1, 2000, "older");
        assert!(e.on_remote(&stale, 3100).is_none());
        let newer = Envelope::clipboard_text("device-c", 2, 4000, "newer");
        assert!(e.on_remote(&newer, 4000).is_some());
    }

    #[test]
    fn replay_text_resends_seen_content() {
        // History re-copy: the text is in the seen-set (it was
        // applied from the peer), but an explicit replay must still
        // send it — without the force flag poll() would drop it.
        let mut e = engine();
        let env = Envelope::clipboard_text("device-b", 1, 2000, "again");
        assert!(e.on_remote(&env, 2000).is_some());
        e.replay_text("again", 3000);
        let out = e.poll(3000).expect("replay must emit");
        assert_eq!(out.msg_type, MessageType::ClipboardText);
        assert_eq!(out.text.as_deref(), Some("again"));
    }

    #[test]
    fn replay_image_resends_seen_content() {
        let mut e = engine();
        let png = png_bytes();
        let env = Envelope::clipboard_image("device-b", 1, 2000, &png);
        assert!(e.on_remote(&env, 2000).is_some());
        e.replay_image(&png, 3000);
        let out = e.poll(3000).expect("replay must emit");
        assert_eq!(out.msg_type, MessageType::ClipboardImage);
        assert_eq!(out.size, Some(png.len() as u64));
    }

    #[test]
    fn replay_respects_pause_and_cap() {
        let mut e = engine();
        e.pause();
        e.replay_text("x", 1000);
        assert!(e.poll(2000).is_none());
        e.resume();
        let big = vec![0u8; MAX_CLIPBOARD_IMAGE_BYTES + 1];
        e.replay_image(&big, 2000);
        assert!(e.poll(3000).is_none());
    }

    #[test]
    fn is_known_reports_seen_hashes() {
        let mut e = engine();
        let env = Envelope::clipboard_text("device-b", 1, 2000, "seen");
        assert!(e.on_remote(&env, 2000).is_some());
        assert!(e.is_known(&hash_text("seen"), 2100));
        assert!(!e.is_known(&hash_text("other"), 2100));
    }
}
