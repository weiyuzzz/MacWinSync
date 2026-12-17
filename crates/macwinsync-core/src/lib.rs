//! MacWinSync core: LAN discovery, pairing, encrypted transport and
//! seamless clipboard-text sync. No GUI dependencies; the Tauri desktop app
//! is a thin shell over this crate.

pub mod acl;
pub mod backoff;
pub mod cli;
pub mod clipboard;
pub mod crypto;
pub mod device;
pub mod discovery;
pub mod filesync;
pub mod handoff;
pub mod history;
pub mod paths;
pub mod protected;
pub mod protocol;
pub mod store;
pub mod sync;
pub mod syncfolder;
pub mod transport;
pub mod wake;

use std::fmt;

/// Write a diagnostic line to stderr without ever panicking.
///
/// `eprintln!` panics when the write fails, and a Windows GUI-subsystem
/// process started from Explorer has no valid std handles — a single
/// warning would then abort the app. Core code uses this instead; the
/// line is still visible when the binary is launched from a terminal.
pub fn diag(msg: impl fmt::Display) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{msg}");
}

/// Error type for the core. Plain strings keep the crate dependency-light;
/// callers map to user-facing messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn err(msg: impl Into<String>) -> Error {
    Error(msg.into())
}

/// Current wall-clock time in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
