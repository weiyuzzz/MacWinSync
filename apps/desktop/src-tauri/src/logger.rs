//! The rotating file logger, startup failure handling, and the
//! poisoned-lock helper.
//!
//! The app is a GUI-subsystem binary with no visible stdout, so
//! diagnostics go to a log file on disk (plus the in-app ring buffer
//! in `state`). All I/O errors are swallowed — logging must never
//! crash the app.
//!
//! `lock_or_recover` lives here because it reports through the file
//! logger: a thread that panics while holding a mutex must not take
//! the app down with it — the next holder recovers the guarded value
//! and a warn lands in the file log (Phase 0, Issue #3).

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// Write a diagnostic line to stderr without panicking.
///
/// `println!`/`eprintln!` abort the process when the write fails, and a
/// GUI-subsystem binary launched from Explorer has no valid std handles.
/// Anything worth keeping goes to the log file; this is only a courtesy
/// for terminal launches.
pub(crate) fn diag(msg: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}

/// Lock a mutex, recovering from poisoning instead of panicking
/// (Phase 0, Issue #3).
///
/// A thread that panics while holding a `Mutex` poisons it, and the
/// old `.lock().unwrap()` then panicked in every other thread that
/// touched the same lock — one thread's panic cascaded into a
/// whole-app crash. Recovering with `into_inner()` is safe here:
/// the guarded values (peer maps, engines, log ring, history) are
/// rebuilt from the next scan / manifest / message, and a partially
/// written entry is at worst one stale line. The recovery is logged
/// once, at warn, to the file log so a poisoned lock stays visible
/// in diagnostics instead of silent.
///
/// Deadlock note: on the success path this takes no other lock. On
/// the poison path it only writes to the file logger, whose own
/// mutex already recovers with `unwrap_or_else(|e| e.into_inner())`
/// — and the file-logger lock is never held while an AppState lock
/// is taken, so lock ordering is unchanged from the old code.
///
/// `parking_lot` was considered and rejected for this fix: it is a
/// new dependency and would change lock semantics for every lock in
/// the app at once. The helper keeps the change reviewable and
/// confined to the 75 call sites that used to unwrap.
pub(crate) fn lock_or_recover<'a, T>(
    mutex: &'a Mutex<T>,
    what: &str,
    logger: &FileLogger,
) -> MutexGuard<'a, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            logger.write_line(&format!(
                "[{}] [warn] mutex poisoned ({}), recovering",
                macwinsync_core::now_ms(),
                what
            ));
            poisoned.into_inner()
        }
    }
}

/// Install a panic hook that records the panic in the file log
/// (Phase 0, Issue #3). A GUI app has no visible stdout, so without
/// this a background thread dying was silent — the tray icon stayed
/// up while sync had stopped. The hook only touches the file
/// logger, never an AppState lock, so it is safe to run on a thread
/// that panicked while holding one. Call once, before any thread
/// spawns; the logger must outlive the process, hence the `Arc`.
pub(crate) fn install_panic_hook(logger: Arc<FileLogger>) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".to_string());
        let line = format!(
            "[{}] [error] panic in thread {name} at {location}: {message}",
            macwinsync_core::now_ms()
        );
        diag(&line);
        logger.write_line(&line);
    }));
}

/// Show a startup-failure dialog (Phase 0, Issue #3). Same
/// platform pattern as `show_already_running_dialog`: native dialog
/// on macOS/Windows, stderr on anything else. Best-effort; errors
/// ignored.
fn show_startup_error_dialog(msg: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(format!(
                "display dialog \"{msg}\" buttons {{\"OK\"}} default button \"OK\" with title \"MacWinSync\""
            ))
            .status();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("powershell")
            .arg("-Command")
            .arg(format!(
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.MessageBox]::Show('{msg}', 'MacWinSync')"
            ))
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        diag(format!("MacWinSync: {msg}"));
    }
}

/// Fail startup gracefully (Phase 0, Issue #3): record the reason in
/// the file log, show the user a dialog, and exit cleanly — instead
/// of the old `.expect(...)` panic, which crashed with no
/// explanation a GUI user could see.
pub(crate) fn fail_startup(logger: &FileLogger, msg: &str) -> ! {
    let line = format!(
        "[{}] [error] startup failed: {msg}",
        macwinsync_core::now_ms()
    );
    diag(&line);
    logger.write_line(&line);
    show_startup_error_dialog(msg);
    std::process::exit(1);
}

/// Rotating file logger (C8). Log lines go to a file on disk as well
/// as the in-app ring buffer, so diagnostics survive restarts and are
/// available when the GUI app has no visible stdout. All I/O errors
/// are swallowed — logging must never crash the app. When the file
/// cannot be opened, the logger is disabled and only the ring buffer
/// is used.
pub(crate) struct FileLogger {
    pub(crate) path: PathBuf,
    file: Mutex<Option<std::fs::File>>,
}

/// Rotate the log file once it passes this size (1 MiB).
const MAX_LOG_FILE_BYTES: u64 = 1024 * 1024;

/// Log file path, per platform (std only, no new deps). Returns None
/// when the home directory cannot be determined.
fn log_file_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var("HOME")
            .ok()
            .map(|home| PathBuf::from(home).join("Library/Logs/MacWinSync/macwinsync.log"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|dir| PathBuf::from(dir).join("MacWinSync/logs/macwinsync.log"))
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var("HOME")
            .ok()
            .map(|home| PathBuf::from(home).join(".local/share/macwinsync/logs/macwinsync.log"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

impl FileLogger {
    pub(crate) fn new() -> Self {
        let path = match log_file_path() {
            Some(p) => p,
            None => {
                return Self {
                    path: PathBuf::new(),
                    file: Mutex::new(None),
                }
            }
        };
        let file = Self::open(&path);
        Self {
            path,
            file: Mutex::new(file),
        }
    }

    /// True when the log file opened successfully.
    pub(crate) fn is_enabled(&self) -> bool {
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Open the log file for appending, creating its directory and
    /// rotating first if it is already over the cap.
    fn open(path: &PathBuf) -> Option<std::fs::File> {
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return None;
            }
        }
        if std::fs::metadata(path)
            .map(|m| m.len() > MAX_LOG_FILE_BYTES)
            .unwrap_or(false)
        {
            Self::rotate(path);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    }

    /// macwinsync.log -> .log.1, .log.1 -> .log.2, old .log.2 dropped.
    fn rotate(path: &PathBuf) {
        let log1 = path.with_extension("log.1");
        let log2 = path.with_extension("log.2");
        let _ = std::fs::remove_file(&log2);
        let _ = std::fs::rename(&log1, &log2);
        let _ = std::fs::rename(path, &log1);
    }

    /// Append one line (no trailing newline in `line`) and flush. If
    /// the file grows past the cap, rotate and reopen fresh. Every
    /// I/O error is swallowed.
    pub(crate) fn write_line(&self, line: &str) {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // Review fix (v0.3.0): retry opening when the handle is
        // missing — a previous rotation may have failed, or the
        // logger started disabled. A missing path (no home dir)
        // stays disabled instead of retrying every line.
        if guard.is_none() && !self.path.as_os_str().is_empty() {
            *guard = Self::open(&self.path);
        }
        let Some(file) = guard.as_mut() else {
            return;
        };
        if file.write_all(line.as_bytes()).is_err() {
            return;
        }
        let _ = file.write_all(b"\n");
        let _ = file.flush();
        let over = file
            .metadata()
            .map(|m| m.len() > MAX_LOG_FILE_BYTES)
            .unwrap_or(false);
        if !over {
            return;
        }
        // Close the handle before rotating: Windows refuses to rename
        // an open file.
        *guard = None;
        drop(guard);
        Self::rotate(&self.path);
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = Self::open(&self.path);
    }
}

#[cfg(test)]
impl FileLogger {
    /// Test-only logger that writes nowhere (no path, no file handle),
    /// so `write_line` is a no-op and nothing touches the disk.
    pub(crate) fn disabled() -> Self {
        Self {
            path: PathBuf::new(),
            file: Mutex::new(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disabled file logger for tests: no path, no file handle,
    /// so `write_line` is a no-op and nothing touches the disk.
    fn disabled_logger() -> FileLogger {
        FileLogger::disabled()
    }

    /// Issue #3 acceptance, at the helper level: a thread that
    /// panics while holding the lock must not take the app down
    /// with it — the next holder recovers the guarded value and a
    /// warn lands in the file log (here a no-op logger, so only
    /// the recovery is asserted).
    #[test]
    fn lock_or_recover_survives_poisoning() {
        let logger = disabled_logger();
        let mutex = Arc::new(Mutex::new(41u32));
        let holder = mutex.clone();
        let handle = std::thread::spawn(move || {
            let mut guard = holder.lock().unwrap();
            *guard = 42;
            panic!("simulated holder panic");
        });
        assert!(handle.join().is_err());
        let guard = lock_or_recover(&mutex, "test", &logger);
        assert_eq!(*guard, 42);
    }

    #[test]
    fn lock_or_recover_returns_value_when_unpoisoned() {
        let logger = disabled_logger();
        let mutex = Mutex::new("hello".to_string());
        let guard = lock_or_recover(&mutex, "test", &logger);
        assert_eq!(*guard, "hello");
    }
}
