use crate::logger::lock_or_recover;
use crate::state::AppState;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, State};

// ---------------------------------------------------------------------------
// Auto-start (v0.4)
// ---------------------------------------------------------------------------
//
// The OS mechanism is the source of truth; settings.json only mirrors
// the user's preference. macOS: a LaunchAgent plist in
// ~/Library/LaunchAgents (label = the bundle id, `com.macwinsync.app`).
// Windows: the HKCU Run key, via reg.exe (no new dependency — shelling
// out to OS tools is already the pattern here: powershell for the
// already-running dialog, explorer for "Open log file"). Linux:
// an XDG autostart .desktop file. The plist/Run value/.desktop Exec
// line always holds `std::env::current_exe()` — the path of the
// running binary — so a debug build and an installed build do not
// fight over one entry, and a moved app is re-pointed on startup.
//
// The entry is only ever written, never loaded: the app is already
// running when the user enables it, and loading a LaunchAgent for a
// running app would launch a second copy (which the single-instance
// guard would reject with a dialog).

#[cfg(target_os = "macos")]
const AUTOSTART_LABEL: &str = "com.macwinsync.app";

/// Path of the currently running binary, as the auto-start entry must
/// record it. None when it cannot be determined (then auto-start is
/// unavailable — better than recording a wrong path).
fn autostart_current_exe() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
fn autostart_entry_path() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{AUTOSTART_LABEL}.plist"))
    })
}

#[cfg(target_os = "macos")]
fn autostart_entry_text() -> Option<String> {
    std::fs::read_to_string(autostart_entry_path()?).ok()
}

#[cfg(target_os = "macos")]
fn autostart_os_enabled() -> bool {
    match (autostart_entry_text(), autostart_current_exe()) {
        (Some(text), Some(exe)) => text.contains(&xml_escape(&exe)),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn autostart_os_entry_exists() -> bool {
    autostart_entry_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    let path = autostart_entry_path().ok_or("cannot find home directory")?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  \
         <string>{AUTOSTART_LABEL}</string>\n  <key>ProgramArguments</key>\n  \
         <array>\n    <string>{}</string>\n  </array>\n  \
         <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n",
        xml_escape(&exe)
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, plist).map_err(|e| e.to_string())
}

#[cfg(target_os = "windows")]
fn autostart_os_enabled() -> bool {
    let Some(exe) = autostart_current_exe() else {
        return false;
    };
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
        ])
        .output();
    let Ok(o) = out else {
        return false;
    };
    if !o.status.success() {
        return false;
    }
    if !exe.is_ascii() {
        // `reg query` renders the value in the console codepage, so
        // a non-ASCII exe path is mangled by from_utf8_lossy and
        // could never match — trust the entry's existence instead
        // (review S6). The entry is one we wrote; a stale path with
        // a non-ASCII exe is a corner the startup rewrite skips
        // rather than rewriting on every launch.
        return true;
    }
    String::from_utf8_lossy(&o.stdout).contains(&exe)
}

#[cfg(target_os = "windows")]
fn autostart_os_entry_exists() -> bool {
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
        ])
        .output();
    matches!(out, Ok(o) if o.status.success())
}

#[cfg(target_os = "windows")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    if !enabled {
        // Deleting a missing value fails; check existence first
        // instead of parsing reg's stderr, whose wording is
        // locale-sensitive (review S6 — on a non-English Windows
        // the old "unable to find" check never matched).
        if !autostart_os_entry_exists() {
            return Ok(());
        }
        let out = std::process::Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "MacWinSync",
                "/f",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "reg delete failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    // The Run value is the quoted exe path (standard for paths with
    // spaces). The binary is GUI-subsystem, so no console window
    // opens at login.
    let value = format!("\"{exe}\"");
    let out = std::process::Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "MacWinSync",
            "/t",
            "REG_SZ",
            "/d",
            &value,
            "/f",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "reg add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn autostart_entry_path() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".config/autostart")
            .join("macwinsync.desktop")
    })
}

#[cfg(target_os = "linux")]
fn autostart_os_enabled() -> bool {
    let Some(exe) = autostart_current_exe() else {
        return false;
    };
    match autostart_entry_path().and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => text.contains(&format!("Exec=\"{exe}\"")),
        None => false,
    }
}

#[cfg(target_os = "linux")]
fn autostart_os_entry_exists() -> bool {
    autostart_entry_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn autostart_os_set(enabled: bool) -> Result<(), String> {
    let path = autostart_entry_path().ok_or("cannot find home directory")?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    let exe = autostart_current_exe().ok_or("cannot determine app path")?;
    // The Exec line is quoted so paths with spaces still work
    // (review S5); the .desktop file is UTF-8, so no codepage issue.
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=MacWinSync\nExec=\"{exe}\"\nX-GNOME-Autostart-enabled=true\n"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, desktop).map_err(|e| e.to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_entry_exists() -> bool {
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn autostart_os_set(_enabled: bool) -> Result<(), String> {
    Err("auto-start is not supported on this platform".to_string())
}

/// Label for the tray menu item, so the state is visible without
/// opening the status window.
pub(crate) fn autostart_menu_label(enabled: bool) -> &'static str {
    if enabled {
        "✓ Start at login"
    } else {
        "Start at login"
    }
}

/// Set auto-start and keep the tray label + settings in sync.
/// The OS write runs first: if it fails, settings are untouched, so
/// the UI never claims auto-start is on when the entry is missing.
pub(crate) fn apply_auto_start(
    _app: &AppHandle,
    state: &Arc<AppState>,
    enabled: bool,
) -> Result<bool, String> {
    autostart_os_set(enabled)?;
    let mut settings = state.store.load_settings().unwrap_or_default();
    settings.auto_start = enabled;
    state
        .store
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;
    if let Some(item) =
        lock_or_recover(&state.autostart_item, "autostart_item", &state.file_logger).as_ref()
    {
        let _ = item.set_text(autostart_menu_label(enabled));
    }
    state.push_log(
        "info",
        if enabled {
            "auto-start enabled".to_string()
        } else {
            "auto-start disabled".to_string()
        },
    );
    Ok(enabled)
}

#[tauri::command]
pub(crate) fn set_auto_start(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    apply_auto_start(&app, &state, enabled)
}

/// Reconcile the auto-start preference with the OS entry on startup
/// (v0.4). The OS entry is the truth: if the user removed it by hand
/// (System Settings, regedit, deleting the plist), the preference
/// turns off instead of being silently recreated. If the entry exists
/// but points at a different path (the app moved), it is rewritten
/// with the current path — the user asked for auto-start, only the
/// location is stale. Never fails startup.
pub(crate) fn sync_autostart_on_startup(state: &Arc<AppState>) {
    let mut enabled = autostart_os_enabled();
    if !enabled && autostart_os_entry_exists() && autostart_os_set(true).is_ok() {
        enabled = true;
        state.push_log(
            "info",
            "auto-start entry updated to the current app location".to_string(),
        );
    }
    let mut settings = state.store.load_settings().unwrap_or_default();
    if settings.auto_start != enabled {
        settings.auto_start = enabled;
        let _ = state.store.save_settings(&settings);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn xml_escape_escapes_markup_chars() {
        assert_eq!(xml_escape("a&b<c>d\"e"), "a&amp;b&lt;c&gt;d&quot;e");
        assert_eq!(xml_escape("plain"), "plain");
    }
}
