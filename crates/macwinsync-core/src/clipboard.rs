//! Clipboard access behind a trait, so the sync engine is testable with a
//! mock. The real implementation uses `arboard` (native clipboard on
//! macOS/Windows; X11/Wayland on Linux).

use crate::Result;

/// Minimal clipboard surface the sync engine needs (v0.1: text only).
pub trait Clipboard: Send {
    fn get_text(&mut self) -> Result<Option<String>>;
    fn set_text(&mut self, text: &str) -> Result<()>;
}

/// Real OS clipboard via arboard.
pub struct SystemClipboard {
    inner: arboard::Clipboard,
}

impl SystemClipboard {
    pub fn new() -> Result<Self> {
        arboard::Clipboard::new()
            .map(|inner| Self { inner })
            .map_err(|e| crate::err(format!("clipboard unavailable: {e}")))
    }
}

impl Clipboard for SystemClipboard {
    fn get_text(&mut self) -> Result<Option<String>> {
        match self.inner.get_text() {
            Ok(t) => Ok(Some(t)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(crate::err(format!("clipboard read failed: {e}"))),
        }
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        self.inner
            .set_text(text)
            .map_err(|e| crate::err(format!("clipboard write failed: {e}")))
    }
}

/// In-memory clipboard for tests and for headless use.
#[derive(Debug, Default, Clone)]
pub struct MockClipboard {
    pub text: Option<String>,
    /// How many times set_text was called (echo-loop detection in tests).
    pub writes: usize,
}

impl MockClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(text: &str) -> Self {
        Self {
            text: Some(text.to_string()),
            writes: 0,
        }
    }
}

impl Clipboard for MockClipboard {
    fn get_text(&mut self) -> Result<Option<String>> {
        Ok(self.text.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        self.text = Some(text.to_string());
        self.writes += 1;
        Ok(())
    }
}
