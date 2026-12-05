//! Clipboard history (v0.4): recent clips kept on this machine only.
//!
//! History is a local convenience, not a sync feature: each machine
//! keeps its own list, and nothing about history ever goes on the
//! wire. A history entry is recorded when the watcher sees a new
//! local copy, or when the reader applies a remote copy — the engine
//! tells the caller which is which via `SyncEngine::is_known`, so an
//! echo of a remote apply is not recorded twice as a "local" copy.
//!
//! Privacy: history holds clipboard contents, and people copy
//! passwords, tokens and private text. It is stored only in the local
//! data dir (`history.json`), capped in count and size, and clearable
//! from the status window. It is never uploaded, never synced, and
//! never leaves the machine except through the normal clipboard sync
//! of the single item the user re-copies.

use crate::sync::hash_bytes;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Max history entries kept (text + images together).
pub const MAX_HISTORY_ENTRIES: usize = 100;
/// Max image entries kept — images are big (PNG base64), so they get
/// their own smaller cap inside the 100.
pub const MAX_HISTORY_IMAGE_ENTRIES: usize = 10;
/// Max estimated serialized size of the whole history file. Above
/// this, the oldest images go first, then the oldest entries.
/// (A 2 MiB PNG is ~2.8 MiB of base64, so this allows roughly five
/// full-size images plus a hundred text clips.)
pub const MAX_HISTORY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    Text,
    Image,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    /// Copied on this machine.
    Local,
    /// Arrived from the peer (and was applied to this clipboard).
    Remote,
}

/// One history entry. Images store the PNG bytes as base64 (the wire
/// format) plus dimensions for display; the UI shows no thumbnail
/// (the CSP has no `data:` allowance), just "Image · WxH · size".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: String,
    pub kind: HistoryKind,
    pub source: HistorySource,
    /// SHA-256 of the text (UTF-8) or the PNG bytes. Used for
    /// dedup against the newest entry, not displayed.
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Payload size in bytes (text UTF-8 length, or PNG byte length).
    pub size_bytes: u64,
    pub ts_ms: u64,
}

impl HistoryEntry {
    pub fn text(text: &str, source: HistorySource, ts_ms: u64) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind: HistoryKind::Text,
            source,
            hash: hash_bytes(text.as_bytes()),
            text: Some(text.to_string()),
            image_b64: None,
            width: None,
            height: None,
            size_bytes: text.len() as u64,
            ts_ms,
        }
    }

    pub fn image(png: &[u8], width: u32, height: u32, source: HistorySource, ts_ms: u64) -> Self {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind: HistoryKind::Image,
            source,
            hash: hash_bytes(png),
            text: None,
            image_b64: Some(B64.encode(png)),
            width: Some(width),
            height: Some(height),
            size_bytes: png.len() as u64,
            ts_ms,
        }
    }

    /// Short preview for the UI list: the text itself (truncated),
    /// or "Image · WxH" for images.
    pub fn preview(&self) -> String {
        match self.kind {
            HistoryKind::Text => {
                let t = self.text.as_deref().unwrap_or("");
                let mut chars = t.chars();
                let short: String = chars.by_ref().take(80).collect();
                if chars.next().is_some() {
                    format!("{short}…")
                } else {
                    short
                }
            }
            HistoryKind::Image => format!(
                "Image · {}×{}",
                self.width.unwrap_or(0),
                self.height.unwrap_or(0)
            ),
        }
    }
}

/// Record one entry at the front (newest first), enforcing the caps.
/// Pure, so it is unit-testable without a store.
///
/// - An entry identical (kind + hash) to the newest entry is skipped:
///   the watcher sees an applied remote copy on its next poll, and
///   re-copying the same thing twice in a row adds nothing.
/// - Count cap: 100 entries, oldest dropped.
/// - Image cap: 10 image entries, oldest image dropped.
/// - Size cap: estimated serialized size over 16 MiB — oldest images
///   go first, then oldest entries of any kind.
pub fn record(entries: &mut VecDeque<HistoryEntry>, entry: HistoryEntry) {
    if let Some(newest) = entries.front() {
        if newest.kind == entry.kind && newest.hash == entry.hash {
            return;
        }
    }
    entries.push_front(entry);
    while entries.len() > MAX_HISTORY_ENTRIES {
        entries.pop_back();
    }
    while entries
        .iter()
        .filter(|e| e.kind == HistoryKind::Image)
        .count()
        > MAX_HISTORY_IMAGE_ENTRIES
    {
        // Drop the oldest image (search from the back).
        if let Some(pos) = entries.iter().rposition(|e| e.kind == HistoryKind::Image) {
            entries.remove(pos);
        } else {
            break;
        }
    }
    while estimated_bytes(entries) > MAX_HISTORY_BYTES {
        // Oldest image first; if none are left, oldest entry.
        if let Some(pos) = entries.iter().rposition(|e| e.kind == HistoryKind::Image) {
            entries.remove(pos);
        } else if entries.pop_back().is_none() {
            break;
        }
    }
}

/// Rough serialized size: payload base64/text plus ~200 bytes of
/// JSON framing per entry. Only used for the size cap, not for any
/// exact accounting.
fn estimated_bytes(entries: &VecDeque<HistoryEntry>) -> usize {
    entries
        .iter()
        .map(|e| {
            let payload = match e.kind {
                HistoryKind::Text => e.text.as_ref().map(|t| t.len()).unwrap_or(0),
                HistoryKind::Image => e.image_b64.as_ref().map(|b| b.len()).unwrap_or(0),
            };
            payload + 200
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_entry(text: &str, ts: u64) -> HistoryEntry {
        HistoryEntry::text(text, HistorySource::Local, ts)
    }

    fn image_entry(png: &[u8], ts: u64) -> HistoryEntry {
        HistoryEntry::image(png, 100, 50, HistorySource::Local, ts)
    }

    #[test]
    fn dedups_identical_newest_entry() {
        let mut h = VecDeque::new();
        record(&mut h, text_entry("hello", 1000));
        record(&mut h, text_entry("hello", 2000));
        assert_eq!(h.len(), 1);
        // A different entry is kept, and re-adding the first one
        // afterwards is a new entry (it is no longer the newest).
        record(&mut h, text_entry("other", 3000));
        assert_eq!(h.len(), 2);
        record(&mut h, text_entry("hello", 4000));
        assert_eq!(h.len(), 3);
        // Same kind matters: a text and an image never dedup each other.
        record(&mut h, image_entry(b"hello", 5000));
        assert_eq!(h.len(), 4);
    }

    #[test]
    fn count_cap_drops_oldest() {
        let mut h = VecDeque::new();
        for i in 0..(MAX_HISTORY_ENTRIES + 5) {
            record(&mut h, text_entry(&format!("clip {i}"), i as u64));
        }
        assert_eq!(h.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(h.front().unwrap().text.as_deref(), Some("clip 104"));
        assert_eq!(h.back().unwrap().text.as_deref(), Some("clip 5"));
    }

    #[test]
    fn image_cap_drops_oldest_image_not_oldest_text() {
        let mut h = VecDeque::new();
        for i in 0..(MAX_HISTORY_IMAGE_ENTRIES + 3) {
            record(&mut h, text_entry(&format!("t{i}"), i as u64));
            record(&mut h, image_entry(&[i as u8], i as u64 + 1000));
        }
        assert_eq!(
            h.iter().filter(|e| e.kind == HistoryKind::Image).count(),
            MAX_HISTORY_IMAGE_ENTRIES
        );
        // The text entries survived: the image cap only evicts images.
        assert!(h.iter().any(|e| e.text.as_deref() == Some("t0")));
    }

    #[test]
    fn text_preview_truncates_long_clips() {
        let long = "x".repeat(200);
        let e = text_entry(&long, 1000);
        let p = e.preview();
        assert!(p.len() < 200);
        assert!(p.ends_with('…'));
        let short = text_entry("hi", 1000);
        assert_eq!(short.preview(), "hi");
        let img = image_entry(&[1, 2, 3], 1000);
        assert_eq!(img.preview(), "Image · 100×50");
    }

    #[test]
    fn size_cap_evicts_oldest_images_first() {
        // Fill with images just under the wire cap: each is ~2.8 MiB
        // base64, so 16 MiB holds about five. Recording a sixth must
        // evict the oldest image, not the text entries.
        let mut h = VecDeque::new();
        record(&mut h, text_entry("keep me", 1));
        let big_png = vec![0u8; 2 * 1024 * 1024];
        for i in 0..6u64 {
            record(&mut h, image_entry(&big_png, 10 + i));
        }
        assert!(h.iter().any(|e| e.text.as_deref() == Some("keep me")));
        assert!(
            estimated_bytes(&h) <= MAX_HISTORY_BYTES,
            "size cap must hold: {}",
            estimated_bytes(&h)
        );
    }
}
