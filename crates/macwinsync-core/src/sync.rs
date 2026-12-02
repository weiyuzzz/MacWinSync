//! Clipboard sync engine: loop prevention, debounce, last-write-wins.
//!
//! The engine is pure logic — it never touches the OS clipboard. The
//! desktop app feeds it local clipboard changes and applies the text it
//! returns from `on_remote`. That makes the tricky parts (echo loops,
//! simultaneous copies) unit-testable.

use crate::protocol::{Envelope, MAX_CLIPBOARD_TEXT_BYTES};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// SHA-256 hex of clipboard text. Used for loop prevention.
pub fn hash_text(text: &str) -> String {
    crate::device::hex_encode(&Sha256::digest(text.as_bytes()))
}

/// Debounce window for local clipboard changes.
pub const DEBOUNCE_MS: u64 = 150;
/// How long a seen hash suppresses re-application.
pub const SEEN_TTL_MS: u64 = 10 * 60 * 1000;
const MAX_SEEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    None,
    Waiting { text: String, ready_at_ms: u64 },
}

/// Pure sync state machine for one device.
pub struct SyncEngine {
    self_id: String,
    paused: bool,
    seq: u64,
    /// (hash, first-seen ms), bounded; suppresses echo loops.
    seen: VecDeque<(String, u64)>,
    /// Last applied remote text, for last-write-wins ordering.
    last_applied: Option<(u64, String)>,
    /// Last text we sent, so we do not re-send our own copy.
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

    /// Called when the OS clipboard changes locally. Returns nothing
    /// immediately (debounce); call `poll` after the debounce window to
    /// get the envelope to send, if any.
    pub fn on_local_clipboard(&mut self, text: &str, now_ms: u64) {
        if self.paused {
            return;
        }
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return; // too large to sync; stays local, documented
        }
        let hash = hash_text(text);
        // Echo of a text we just applied from the peer: ignore.
        if self.seen_contains(&hash, now_ms) {
            return;
        }
        if self.last_sent_hash.as_deref() == Some(hash.as_str()) {
            return;
        }
        self.pending = Pending::Waiting {
            text: text.to_string(),
            ready_at_ms: now_ms + DEBOUNCE_MS,
        };
    }

    /// Emit the pending local change once the debounce window has passed.
    /// Returns the envelope to send, or None.
    pub fn poll(&mut self, now_ms: u64) -> Option<Envelope> {
        if self.paused {
            return None;
        }
        let (text, ready_at) = match &self.pending {
            Pending::Waiting { text, ready_at_ms } => (text.clone(), *ready_at_ms),
            Pending::None => return None,
        };
        if now_ms < ready_at {
            return None;
        }
        self.pending = Pending::None;
        let hash = hash_text(&text);
        // Re-check: it may have become an echo while waiting.
        if self.seen_contains(&hash, now_ms) {
            return None;
        }
        self.seq += 1;
        self.last_sent_hash = Some(hash.clone());
        self.remember(&hash, now_ms);
        // Last-write-wins watermark (finding 2): a local send counts as
        // our latest write, so a stale remote copy with an older
        // timestamp must not overwrite it afterwards.
        self.last_applied = Some((now_ms, self.self_id.clone()));
        Some(Envelope::clipboard_text(
            &self.self_id,
            self.seq,
            now_ms,
            &text,
        ))
    }

    /// Called with an envelope received from a peer. Returns the text to
    /// write to the local clipboard, or None if it must be ignored.
    pub fn on_remote(&mut self, env: &Envelope, now_ms: u64) -> Option<String> {
        if self.paused {
            return None;
        }
        if env.msg_type != crate::protocol::MessageType::ClipboardText {
            return None;
        }
        if env.origin == self.self_id {
            return None; // our own message bounced back
        }
        let text = env.text.as_ref()?;
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }
        // Always recompute the hash (finding 16): never trust the hash
        // the peer put in the envelope — a wrong hash would mis-record
        // the seen-set and cause an echo re-send.
        let hash = hash_text(text);
        if self.seen_contains(&hash, now_ms) {
            return None; // echo / duplicate
        }
        // Last-write-wins: only apply if (ts, origin) is strictly newer
        // than the last applied remote text.
        if let Some((last_ts, last_origin)) = &self.last_applied {
            if (env.ts_ms, env.origin.clone()) <= (*last_ts, last_origin.clone()) {
                return None;
            }
        }
        self.remember(&hash, now_ms);
        self.last_applied = Some((env.ts_ms, env.origin.clone()));
        Some(text.clone())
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

    fn engine() -> SyncEngine {
        SyncEngine::new("device-a")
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
        assert_eq!(e.on_remote(&env, 2000).as_deref(), Some("from-b"));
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
        assert_eq!(e.on_remote(&newer, 3000).as_deref(), Some("Z"));
    }

    #[test]
    fn mismatched_envelope_hash_is_recomputed() {
        // Finding 16: a peer-sent hash must not poison the seen-set.
        let mut e = engine();
        let mut env = Envelope::clipboard_text("device-b", 1, 2000, "real");
        env.hash = Some("deadbeef".to_string());
        assert_eq!(e.on_remote(&env, 2000).as_deref(), Some("real"));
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
    fn rapid_retype_is_coalesced_to_latest() {
        let mut e = engine();
        e.on_local_clipboard("first", 1000);
        e.on_local_clipboard("second", 1100);
        let env = e.poll(1100 + DEBOUNCE_MS).expect("envelope");
        assert_eq!(env.text.as_deref(), Some("second"));
    }
}
