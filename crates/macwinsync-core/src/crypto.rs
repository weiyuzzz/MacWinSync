//! Pairing codes.
//!
//! The pairing code is a random 6-digit secret generated per device at
//! startup and shown in that device's tray menu ("Show pairing code").
//! To pair, the user types the *receiving* device's code into the
//! initiating device; the receiver accepts only if the code matches its
//! own displayed code and the user opened the 60 s pairing window. The
//! code is a confirmation value, not a cryptographic secret: it stops
//! accidental pairing and casual LAN snooping, but the real trust anchor
//! is the explicit accept on the receiving device plus the pinned
//! certificate fingerprint afterwards. This matches the LocalSend /
//! KDE Connect model (user confirmation on both ends) and is documented
//! as a v0.1 limitation in DESIGN.md.

use rand::Rng;

/// A 6-digit pairing code, zero-padded when displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode(pub String);

impl PairingCode {
    /// Generate a fresh random code (`000000`–`999999`).
    pub fn generate() -> Self {
        let n: u32 = rand::rng().random_range(0..1_000_000);
        Self(format!("{n:06}"))
    }

    /// Parse/validate user input: exactly 6 ASCII digits.
    pub fn parse(input: &str) -> Option<Self> {
        let t = input.trim();
        if t.len() == 6 && t.bytes().all(|b| b.is_ascii_digit()) {
            Some(Self(t.to_string()))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
