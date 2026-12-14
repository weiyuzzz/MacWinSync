//! Clipboard access behind a trait, so the sync engine is testable with a
//! mock. The real implementation uses `arboard` (native clipboard on
//! macOS/Windows; X11/Wayland on Linux).
//!
//! v0.4 adds images: `arboard` hands out raw RGBA bytes, which are
//! encoded to PNG for the wire (see `encode_png` / `decode_png`).
//! PNG is deterministic for the same RGBA input, so the PNG bytes
//! double as the change-detection and loop-prevention hash input.

use crate::Result;

/// Minimal clipboard surface the sync engine needs (v0.1: text only;
/// v0.4: text + images).
pub trait Clipboard: Send {
    fn get_text(&mut self) -> Result<Option<String>>;
    fn set_text(&mut self, text: &str) -> Result<()>;
    /// Raw RGBA image currently on the clipboard, if any.
    /// `ContentNotAvailable` (no image) maps to `Ok(None)`, like text.
    fn get_image(&mut self) -> Result<Option<arboard::ImageData<'static>>>;
    fn set_image(&mut self, image: arboard::ImageData<'static>) -> Result<()>;
    /// Cheap generation counter for the OS clipboard, when the
    /// platform has one (Phase 3, #15): macOS `NSPasteboard
    /// changeCount`, Windows `GetClipboardSequenceNumber`. The
    /// counter advances once per clipboard change and costs no
    /// clipboard open, so the watcher can tell "changed" from
    /// "unchanged" without the two reads + image memcmp per tick.
    /// `Ok(None)` where the platform has no such counter (Linux):
    /// the caller falls back to reading the clipboard every tick.
    /// An `Err` is transient (read the clipboard this tick).
    fn change_count(&mut self) -> Result<Option<u64>> {
        Ok(None)
    }
}

/// How many clipboard changes happened between two reads of the
/// platform generation counter that the watcher never saw (Phase 3,
/// #15): the counter moved by `current - previous`, and only the
/// latest of those changes is still on the clipboard to read, so
/// all but one were missed. 0 when nothing changed or exactly one
/// change happened. A backwards jump (the 32-bit Windows counter
/// wrapping) counts as a single change, not a huge miss count.
pub fn missed_clipboard_changes(previous: u64, current: u64) -> u64 {
    current.saturating_sub(previous).saturating_sub(1)
}

/// Encode raw RGBA clipboard pixels to PNG bytes (deterministic for
/// the same input, so the same clipboard image always yields the same
/// bytes — the watcher hashes these to detect changes).
pub fn encode_png(image: &arboard::ImageData<'_>) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut buf = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut buf);
    encoder
        .write_image(
            &image.bytes,
            image.width as u32,
            image.height as u32,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| crate::err(format!("PNG encode failed: {e}")))?;
    Ok(buf)
}

/// Largest decoded clipboard image, in pixels (v0.4, review S1).
/// A 2 MiB flat-colour PNG can decode to hundreds of megapixels
/// (20000x20000 is 1.6 GB of RGBA) — the compressed cap alone does
/// not bound the allocation. 16 MP (64 MiB RGBA) covers 5K displays
/// and ultrawides; anything bigger is rejected before decoding.
pub const MAX_CLIPBOARD_IMAGE_PIXELS: u64 = 16_777_216;

/// True when `bytes` start with the 8-byte PNG signature.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
}

/// Width and height from a PNG's IHDR chunk, without decoding the
/// image data. Layout: 8-byte signature, 4-byte chunk length,
/// "IHDR" (4 bytes), then width and height as big-endian u32s.
/// None when the bytes are not a PNG or are too short to hold IHDR.
pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if !is_png(png) || png.len() < 24 || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((width, height))
}

/// Decode PNG bytes back to raw RGBA pixels for `arboard::set_image`.
/// Rejects non-PNG input and images whose RGBA size overflows usize.
pub fn decode_png(png: &[u8]) -> Result<arboard::ImageData<'static>> {
    // Bound the allocation before decoding (review S1): read the
    // dimensions from IHDR first and reject absurd sizes.
    match png_dimensions(png) {
        Some((w, h)) if (w as u64) * (h as u64) <= MAX_CLIPBOARD_IMAGE_PIXELS => {}
        _ => {
            return Err(crate::err(format!(
                "PNG image too large or not a PNG (max {} MP)",
                MAX_CLIPBOARD_IMAGE_PIXELS / 1_000_000
            )))
        }
    }
    let img =
        image::load_from_memory(png).map_err(|e| crate::err(format!("PNG decode failed: {e}")))?;
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    // Second check, in case the header lied about the dimensions.
    if (width as u64) * (height as u64) > MAX_CLIPBOARD_IMAGE_PIXELS {
        return Err(crate::err("PNG image too large after decode"));
    }
    Ok(arboard::ImageData {
        width,
        height,
        bytes: std::borrow::Cow::Owned(rgba.into_raw()),
    })
}

/// Real OS clipboard via arboard.
pub struct SystemClipboard {
    inner: arboard::Clipboard,
}

impl SystemClipboard {
    pub fn files(&mut self) -> Option<Vec<std::path::PathBuf>> {
        self.inner.get().file_list().ok().filter(|v| !v.is_empty())
    }

    pub fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<()> {
        self.inner
            .set()
            .file_list(paths)
            .map_err(|e| crate::err(format!("clipboard file list failed: {e}")))
    }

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

    /// macOS: `NSPasteboard.changeCount` (Phase 3, #15). No
    /// clipboard open, no contents read — just the generation
    /// counter. Safe calls in objc2 0.6 (same pattern as the
    /// `NSProcessInfo` calls in the desktop's `prevent_app_nap`).
    #[cfg(target_os = "macos")]
    fn change_count(&mut self) -> Result<Option<u64>> {
        use objc2_app_kit::NSPasteboard;
        let count = NSPasteboard::generalPasteboard().changeCount();
        Ok(Some(u64::try_from(count).unwrap_or(0)))
    }

    /// Windows: `GetClipboardSequenceNumber` (Phase 3, #15). A
    /// 32-bit counter in user32, advanced once per clipboard
    /// change; zero-extended here — a wrap reads as a single
    /// change in `missed_clipboard_changes`, not a huge jump.
    #[cfg(target_os = "windows")]
    fn change_count(&mut self) -> Result<Option<u64>> {
        let n = unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        Ok(Some(n as u64))
    }

    fn set_text(&mut self, text: &str) -> Result<()> {
        // The Windows clipboard is a single process-wide lock:
        // `OpenClipboard` fails ("Could not place the specified text to
        // the clipboard") whenever any other process — including our own
        // watcher thread's clipboard read — holds it open. Once open
        // succeeds, arboard empties the clipboard before writing, so a
        // failure at that stage both loses the synced text and wipes
        // what the user had copied. Retry a few times before giving up.
        let mut last: Option<String> = None;
        for attempt in 0..4 {
            match self.inner.set_text(text) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last = Some(e.to_string());
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(40));
                    }
                }
            }
        }
        Err(crate::err(format!(
            "clipboard write failed: {}",
            last.unwrap_or_else(|| "unknown".to_string())
        )))
    }

    fn get_image(&mut self) -> Result<Option<arboard::ImageData<'static>>> {
        match self.inner.get_image() {
            Ok(img) => Ok(Some(img)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(crate::err(format!("clipboard image read failed: {e}"))),
        }
    }

    fn set_image(&mut self, image: arboard::ImageData<'static>) -> Result<()> {
        // Same Windows-lock hazard as set_text (see above): retry a
        // few times before giving up, for the same reason.
        let mut last: Option<String> = None;
        for attempt in 0..4 {
            match self.inner.set_image(image.clone()) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last = Some(e.to_string());
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(40));
                    }
                }
            }
        }
        Err(crate::err(format!(
            "clipboard image write failed: {}",
            last.unwrap_or_else(|| "unknown".to_string())
        )))
    }
}

/// In-memory clipboard for tests and for headless use.
#[derive(Debug, Default, Clone)]
pub struct MockClipboard {
    pub text: Option<String>,
    /// How many times set_text was called (echo-loop detection in tests).
    pub writes: usize,
    pub image: Option<arboard::ImageData<'static>>,
    /// How many times set_image was called.
    pub image_writes: usize,
}

impl MockClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(text: &str) -> Self {
        Self {
            text: Some(text.to_string()),
            writes: 0,
            image: None,
            image_writes: 0,
        }
    }

    pub fn with_image(image: arboard::ImageData<'static>) -> Self {
        Self {
            text: None,
            writes: 0,
            image: Some(image),
            image_writes: 0,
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

    fn get_image(&mut self) -> Result<Option<arboard::ImageData<'static>>> {
        Ok(self.image.clone())
    }

    fn set_image(&mut self, image: arboard::ImageData<'static>) -> Result<()> {
        self.image = Some(image);
        self.image_writes += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_image() -> arboard::ImageData<'static> {
        // 2x2 RGBA: red, green, blue, white.
        arboard::ImageData {
            width: 2,
            height: 2,
            bytes: std::borrow::Cow::Owned(vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ]),
        }
    }

    #[test]
    fn png_round_trip_is_lossless_and_deterministic() {
        let img = test_image();
        let png1 = encode_png(&img).unwrap();
        let png2 = encode_png(&img).unwrap();
        // Same input -> same bytes (needed for change detection).
        assert_eq!(png1, png2);
        assert!(png1.len() > 8);
        // PNG magic.
        assert_eq!(&png1[..8], b"\x89PNG\r\n\x1a\n");
        let back = decode_png(&png1).unwrap();
        assert_eq!(back.width, 2);
        assert_eq!(back.height, 2);
        assert_eq!(back.bytes.as_ref(), img.bytes.as_ref());
    }

    #[test]
    fn png_decode_rejects_garbage() {
        assert!(decode_png(b"not a png").is_err());
        assert!(decode_png(&[]).is_err());
    }

    #[test]
    fn png_dimensions_reads_ihdr() {
        // Hand-built minimal header: signature + length 13 + "IHDR"
        // + width/height as big-endian u32s.
        let mut header = Vec::new();
        header.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        header.extend_from_slice(&13u32.to_be_bytes());
        header.extend_from_slice(b"IHDR");
        header.extend_from_slice(&640u32.to_be_bytes());
        header.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_dimensions(&header), Some((640, 480)));
        assert!(is_png(&header));
        assert_eq!(png_dimensions(b"not a png"), None);
        assert!(!is_png(b"not a png"));
        assert_eq!(png_dimensions(&[]), None);
    }

    #[test]
    fn png_decode_rejects_huge_dimensions_before_decoding() {
        // Review S1: a header claiming 20000x20000 (400 MP, 1.6 GB
        // of RGBA) must be rejected from the IHDR alone, without the
        // decoder ever allocating for it.
        let mut header = Vec::new();
        header.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        header.extend_from_slice(&13u32.to_be_bytes());
        header.extend_from_slice(b"IHDR");
        header.extend_from_slice(&20000u32.to_be_bytes());
        header.extend_from_slice(&20000u32.to_be_bytes());
        assert_eq!(png_dimensions(&header), Some((20000, 20000)));
        assert!(decode_png(&header).is_err());
    }

    #[test]
    fn mock_clipboard_image_round_trip() {
        let mut c = MockClipboard::new();
        assert!(c.get_image().unwrap().is_none());
        c.set_image(test_image()).unwrap();
        assert_eq!(c.image_writes, 1);
        let back = c.get_image().unwrap().unwrap();
        assert_eq!(back.width, 2);
        assert_eq!(back.bytes.as_ref(), test_image().bytes.as_ref());
    }

    #[test]
    fn missed_changes_counts_only_unseen_copies() {
        // No movement, or exactly one change: nothing was missed —
        // the latest is still on the clipboard to read.
        assert_eq!(missed_clipboard_changes(7, 7), 0);
        assert_eq!(missed_clipboard_changes(7, 8), 0);
        // Two changes between ticks: the first is gone.
        assert_eq!(missed_clipboard_changes(7, 9), 1);
        assert_eq!(missed_clipboard_changes(0, 5), 4);
        // A backwards jump (32-bit counter wrap) is one change,
        // not a huge miss count.
        assert_eq!(missed_clipboard_changes(u64::MAX - 1, 3), 0);
    }

    #[test]
    fn change_count_defaults_to_none() {
        // Platforms without a generation counter (and the mock):
        // the watcher falls back to reading every tick.
        let mut c = MockClipboard::new();
        assert_eq!(c.change_count().unwrap(), None);
    }
}
