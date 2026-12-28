//! Only the main window may request the release selected by the native updater.
//! Never accept a download URL, public key or installer bytes over IPC.
use std::time::Duration;
use tauri::{async_runtime::Mutex, AppHandle, Emitter, State, WebviewWindow};
use tauri_plugin_updater::{Error, Update, UpdaterExt};

#[derive(Default)]
pub(crate) struct Pending(Mutex<Option<Update>>);

fn release_url(version: &str, url: &str) -> bool {
    let prefix = format!("https://github.com/weiyuzzz/MacWinSync/releases/download/v{version}/");
    url.strip_prefix(&prefix)
        .is_some_and(|file| !file.is_empty() && !file.contains(['/', '?', '#']))
}

#[tauri::command]
pub(crate) async fn check_update(
    app: AppHandle,
    window: WebviewWindow,
    pending: State<'_, Pending>,
) -> Result<Option<String>, &'static str> {
    if window.label() != "main" {
        return Err("window");
    }
    let mut slot = pending.0.try_lock().map_err(|_| "busy")?;
    *slot = None;
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(15))
        .version_comparator(|current, release| {
            release.version.pre.is_empty() && release.version.cmp_precedence(&current).is_gt()
        })
        .build()
        .map_err(|_| "config")?;
    let Some(mut update) = updater.check().await.map_err(|err| match err {
        Error::Reqwest(_) => "network",
        _ => "manifest",
    })?
    else {
        return Ok(None);
    };
    if !release_url(&update.version, update.download_url.as_str()) || update.signature.is_empty() {
        return Err("manifest");
    }
    update.timeout = Some(Duration::from_secs(300));
    let version = update.version.clone();
    *slot = Some(update);
    Ok(Some(version))
}

#[tauri::command]
pub(crate) async fn install_update(
    app: AppHandle,
    window: WebviewWindow,
    pending: State<'_, Pending>,
    version: String,
) -> Result<(), &'static str> {
    if window.label() != "main" {
        return Err("window");
    }
    // Hold the guard through installation, including the system permission prompt.
    let slot = pending.0.try_lock().map_err(|_| "busy")?;
    let update = slot
        .as_ref()
        .filter(|u| u.version == version)
        .ok_or("stale")?;
    let mut received = 0u64;
    let mut last = 0;
    let bytes = update
        .download(
            |chunk, total| {
                received += chunk as u64;
                if let Some(total) = total.filter(|n| *n > 0) {
                    let percent = (received * 100 / total).min(100);
                    if percent > last {
                        last = percent;
                        let _ = window.emit("macwinsync:update-progress", percent);
                    }
                }
            },
            || {},
        )
        .await
        .map_err(|err| match err {
            Error::Reqwest(_) | Error::Network(_) => "download",
            _ => "signature",
        })?;

    // download() verifies the package AND the signed version before we interrupt input.
    let _ = window.emit("macwinsync:update-progress", "installing");
    crate::input::stop_input(app.clone());
    update.install(bytes).map_err(|_| "install")?;
    // NSIS exits the process and relaunches the app. macOS replaces the bundle in place.
    app.request_restart();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_assets_to_the_announced_release() {
        let url =
            "https://github.com/weiyuzzz/MacWinSync/releases/download/v1.2.0/MacWinSync.app.tar.gz";
        assert!(release_url("1.2.0", url));
        assert!(!release_url("1.2.1", url));
        for bad in [
            url.replace("https:", "http:"),
            url.replace("github.com", "github.com.example.org"),
            url.replace("weiyuzzz", "other"),
            format!("{url}/extra"),
        ] {
            assert!(!release_url("1.2.0", &bad));
        }
    }
}
