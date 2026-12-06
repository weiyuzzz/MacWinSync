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

/// Secret heuristic (Phase 2, Issue #5): what counts as
/// "suspected-secret content" that the history filter drops when
/// `SyncSettings::history_filter_secrets` is on. The rule is
/// deliberately narrow — a false positive only costs one history
/// entry, but a false negative leaks a password — and it only ever
/// applies to a *single-token* clip, never to prose:
///
/// 1. A pasted private-key block (`-----BEGIN ...`) is always a
///    secret, whatever else surrounds it.
/// 2. A `http(s)://` URL is never a secret by this rule: long URLs
///    are common clipboard content and usually not credentials.
///    (A token *inside* a URL query string is a known blind spot —
///    see the `looks_like_secret` docs.)
/// 3. A known token prefix (`sk-`, `ghp_`, `AKIA`, `xoxb-`, …) at
///    length >= 16 is a secret.
/// 4. Otherwise the clip must have no whitespace at all (a token,
///    not prose) and be at least `SECRET_MIN_LEN` chars.
/// 5. Then it is a secret when either (a) it is at least
///    `SECRET_LONG_LEN` chars with Shannon entropy >=
///    `SECRET_MIN_ENTROPY_LONG` bits/byte — a long random blob of any
///    alphabet, e.g. a 40-char lowercase API key — or (b) it mixes
///    at least `SECRET_MIN_CLASSES` of {lower, upper, digit, symbol}
///    with entropy >= `SECRET_MIN_ENTROPY` bits/byte, or (c) it is
///    at least `SECRET_LONG_LEN` hex chars with entropy >= 3.0
///    bits/byte (a digest/key, whose entropy caps at 4.0 by
///    construction; the floor excludes degenerate repeats like
///    "aaaa…", which are hex but not keys).
///
/// Images are never scanned: the filter is text-only by design.
pub const SECRET_MIN_LEN: usize = 20;
pub const SECRET_LONG_LEN: usize = 32;
pub const SECRET_MIN_ENTROPY: f64 = 4.0;
pub const SECRET_MIN_ENTROPY_LONG: f64 = 4.5;
pub const SECRET_MIN_CLASSES: usize = 3;

/// Token prefixes issued by well-known services. Matched
/// case-sensitively — the issuers fix the case (`sk-` is always
/// lowercase, `AKIA` always uppercase).
pub const SECRET_KNOWN_PREFIXES: &[&str] = &[
    "sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "AKIA", "xoxb-", "xoxp-", "xoxa-", "xoxr-",
    "xoxs-", "glpat-", "dop_v1_", "hf_",
];

/// Shannon entropy in bits per byte. English prose sits around
/// 4.0–4.2 bits/byte *with* spaces; a random token is 4.5+ (lowercase
/// only) to ~6 (base64). The two thresholds above straddle that gap.
fn shannon_entropy_bits_per_byte(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0u64; 256];
    for &b in bytes {
        counts[b as usize] += 1;
    }
    let n = bytes.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

fn char_classes(text: &str) -> usize {
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    for c in text.chars() {
        if c.is_lowercase() {
            lower = true;
        } else if c.is_uppercase() {
            upper = true;
        } else if c.is_ascii_digit() {
            digit = true;
        } else {
            symbol = true;
        }
    }
    [lower, upper, digit, symbol].iter().filter(|&&b| b).count()
}

/// Does this clipboard text look like a secret (password, token,
/// private key) that should not be kept in history? Pure, so the
/// rule is unit-testable — see `SECRET_*` above for the exact
/// definition. Best-effort by design: it catches the common shapes
/// (API keys, JWTs, hex digests, PEM blocks) and deliberately does
/// not try to catch a password inside prose or a token inside a URL
/// — those need a human looking at the clip, not a heuristic.
pub fn looks_like_secret(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    // 1. A pasted private-key block, whatever surrounds it.
    if t.contains("-----BEGIN ") {
        return true;
    }
    // 2. URLs are ordinary clipboard content, not secrets.
    {
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return false;
        }
    }
    // 3. Known token prefixes.
    if t.chars().count() >= 16 && SECRET_KNOWN_PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    // 4. From here on: a single whitespace-free token, long enough
    // to be a confident call.
    if t.chars().any(char::is_whitespace) {
        return false;
    }
    let n = t.chars().count();
    if n < SECRET_MIN_LEN {
        return false;
    }
    // 5a. Long high-entropy blob, any alphabet.
    let entropy = shannon_entropy_bits_per_byte(t.as_bytes());
    if n >= SECRET_LONG_LEN && entropy >= SECRET_MIN_ENTROPY_LONG {
        return true;
    }
    // 5b. Shorter, but mixed character classes + high entropy.
    if char_classes(t) >= SECRET_MIN_CLASSES && entropy >= SECRET_MIN_ENTROPY {
        return true;
    }
    // 5c. Long hex digest/key (entropy caps at 4.0 by construction,
    // so the bar is lower — but still above degenerate repeats:
    // "aaaa…" is hex too, and it is not a key).
    if n >= SECRET_LONG_LEN && entropy >= 3.0 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    false
}

/// Drop entries older than `max_age_ms` (measured against `now_ms`).
/// Pure, so it is unit-testable without a store. `None` means no
/// expiry is configured: nothing is pruned. Returns how many entries
/// were removed. Entries dated in the future (clock skew, or a peer
/// clock ahead) are kept — expiry must never delete on a guess.
pub fn prune_expired(
    entries: &mut VecDeque<HistoryEntry>,
    now_ms: u64,
    max_age_ms: Option<u64>,
) -> usize {
    let Some(max_age) = max_age_ms else {
        return 0;
    };
    let before = entries.len();
    entries.retain(|e| now_ms.saturating_sub(e.ts_ms) <= max_age);
    before - entries.len()
}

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
    fn secret_heuristic_known_prefixes() {
        // Issued token prefixes are secrets at any plausible length.
        // NOTE: these are deliberately fake shapes (hyphens / TEST
        // markers) — a realistic-looking token in a test would trip
        // GitHub push protection's secret scanning.
        assert!(looks_like_secret("sk-TEST-NOT-A-REAL-KEY-1234567890"));
        assert!(looks_like_secret("ghp_TESTTOKEN-NOT-REAL-1234567890"));
        assert!(looks_like_secret("AKIA-TEST-KEY-NOT-REAL"));
        assert!(looks_like_secret("xoxb-TEST-TOKEN-NOT-A-REAL-SECRET"));
        // Too short to be a real issued token: not a confident call.
        assert!(!looks_like_secret("sk-abc"));
        assert!(!looks_like_secret("ghp_abc"));
    }

    #[test]
    fn secret_heuristic_pem_block() {
        assert!(looks_like_secret(
            "-----BEGIN PRIVATE KEY-----\nTESTFAKEKEYBODY1234567890\n-----END PRIVATE KEY-----"
        ));
        assert!(looks_like_secret(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE="
        ));
    }

    #[test]
    fn secret_heuristic_high_entropy_tokens() {
        // 64-char hex digest.
        assert!(looks_like_secret(
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        ));
        // JWT: three base64 segments, no whitespace. The signature
        // below is a fake marker, not the jwt.io example signature.
        assert!(looks_like_secret(
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.TEST-NOT-A-REAL-SIGNATURE-1234567890"
        ));
        // 43-char mixed base64 token.
        assert!(looks_like_secret(
            "X7kP9mQ2vR8tY4wN6bJ1hG3fD5sA0zC9xV2nM8qL4jK"
        ));
        // 36-char random lowercase token (no classes to lean on —
        // the long high-entropy branch catches it).
        assert!(looks_like_secret("xkqzvjwnbmplfhtydgrsacoeiuzqkxjvnm"));
        // Short mixed token: classes + entropy branch.
        assert!(looks_like_secret("Ab3$xY9!qW2#eR5&tU8*Zk"));
    }

    #[test]
    fn secret_heuristic_prose_and_ordinary_clips_are_not_secrets() {
        assert!(!looks_like_secret("hello world"));
        assert!(!looks_like_secret("Tr0ub4dor&3"));
        assert!(!looks_like_secret(
            "The quick brown fox jumps over the lazy dog and runs away quickly"
        ));
        assert!(!looks_like_secret("correct horse battery staple"));
        assert!(!looks_like_secret(
            "let token = \"abc123\"; // see the docs"
        ));
        // A 20-digit number is not a secret by this rule.
        assert!(!looks_like_secret("12345678901234567890"));
        // Repeated characters carry no entropy.
        assert!(!looks_like_secret("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        // A long single English word: low entropy, one class.
        assert!(!looks_like_secret(
            "pneumonoultramicroscopicsilicovolcanoconiosis"
        ));
        // A long URL is ordinary clipboard content, not a credential.
        assert!(!looks_like_secret(
            "https://example.com/some/very/long/path/to/a/page?x=1&y=2&z=3"
        ));
        assert!(!looks_like_secret(""));
        assert!(!looks_like_secret("   "));
    }

    #[test]
    fn prune_expired_drops_only_old_entries() {
        let mut h = VecDeque::new();
        record(&mut h, text_entry("old", 1_000));
        record(&mut h, text_entry("recent", 9_000));
        record(&mut h, text_entry("future", 99_000));
        // now = 10_000, max age 5_000: only "old" (age 9_000) goes.
        let pruned = prune_expired(&mut h, 10_000, Some(5_000));
        assert_eq!(pruned, 1);
        assert_eq!(h.len(), 2);
        assert!(h.iter().any(|e| e.text.as_deref() == Some("recent")));
        // A future-dated entry (clock skew) is kept, never deleted
        // on a guess.
        assert!(h.iter().any(|e| e.text.as_deref() == Some("future")));
        // No expiry configured: nothing is pruned.
        assert_eq!(prune_expired(&mut h, 10_000, None), 0);
        assert_eq!(h.len(), 2);
        // Zero max age prunes everything not from exactly now.
        assert_eq!(prune_expired(&mut h, 10_000, Some(0)), 1);
        assert_eq!(h.len(), 1);
        assert_eq!(h.front().unwrap().text.as_deref(), Some("future"));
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
