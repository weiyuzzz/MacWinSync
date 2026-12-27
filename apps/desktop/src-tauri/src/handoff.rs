//! Explicit file handoff, separate from folder sync. Native drops and
//! clipboard copies are untrusted suggestions until confirmed locally.
use crate::{input::APP, state::AppState};
use macwinsync_core::{
    clipboard::{Clipboard, SystemClipboard},
    protocol::{Envelope, CAP_PROBE_ONLY},
    store::Sharing,
    transfer::{self, Offer},
    transport::{send_envelope, TlsServerStream},
};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
pub(crate) const FILES: u32 = CAP_PROBE_ONLY | 0x200;
static TRANSFER: Mutex<()> = Mutex::new(());
// Only one offer (in either direction) may own the progress UI.
static ACTIVE: Mutex<Option<std::net::TcpStream>> = Mutex::new(None);
struct Active;
impl Active {
    fn attach(socket: &std::net::TcpStream, epoch: u64) -> io::Result<Self> {
        let mut slot = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if epoch != EPOCH.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        *slot = Some(socket.try_clone()?);
        Ok(Self)
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
static EPOCH: AtomicU64 = AtomicU64::new(0);
static STATUS: Mutex<&str> = Mutex::new("");
pub(crate) fn status() -> &'static str {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner())
}
fn report(s: &'static str) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = s;
}
#[tauri::command]
pub(crate) fn cancel_handoff() {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Some(s) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
    report("");
}
fn inbox() -> io::Result<PathBuf> {
    Ok(APP
        .get()
        .ok_or(io::ErrorKind::NotConnected)?
        .path()
        .download_dir()
        .map_err(io::Error::other)?
        .join("MacWinSync"))
}
fn permitted(s: &AppState, p: &Sharing, epoch: u64) -> bool {
    p.files
        && EPOCH.load(Ordering::Acquire) == epoch
        && !s.is_paused()
        && s.get_conn(&p.id).is_some()
}
pub(crate) fn suggest(s: Arc<AppState>, paths: Vec<PathBuf>, copy: bool) {
    if !(1..=32).contains(&paths.len()) {
        return;
    }
    let epoch = EPOCH.load(Ordering::Acquire);
    let p = s.store.sharing();
    if !permitted(&s, &p, epoch) || (copy && !p.clipboard_files) {
        return;
    }
    let Ok(dir) = inbox() else { return };
    if copy && paths.iter().any(|x| x.starts_with(&dir)) {
        return;
    }
    let Some(peer) = s
        .paired_by_fingerprint(&p.fingerprint)
        .filter(|x| x.id == p.id)
    else {
        return;
    };
    std::thread::spawn(move || {
        let Ok(_guard) = TRANSFER.try_lock() else {
            return;
        };
        let Some(app) = APP.get() else { return };
        // A clipboard entry can refer to a network share. Do not open it or
        // query its metadata before the user sees and approves the full paths.
        if paths
            .iter()
            .any(|x| !x.is_absolute() || x.to_string_lossy().chars().any(char::is_control))
        {
            return;
        }
        let names = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let message = format!(
            "发送这些文件？ / Send these files?\n{} · {}\n\n{}",
            peer.name, p.fingerprint, names
        );
        if !app
            .dialog()
            .message(message)
            .title("MacWinSync")
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show()
            || !permitted(&s, &p, epoch)
        {
            return;
        }
        report("sending");
        let result = send(&s, &p, &paths, epoch);
        if epoch != EPOCH.load(Ordering::Acquire) {
            return;
        }
        match result {
            Ok(()) => report("sent"),
            Err(e) => {
                report("failed");
                s.push_log("warn", format!("File handoff failed: {}", e.kind()));
            }
        }
    });
}
fn send(s: &AppState, p: &Sharing, paths: &[PathBuf], epoch: u64) -> io::Result<()> {
    let list = paths
        .iter()
        .map(|x| Offer::at(x))
        .collect::<io::Result<Vec<_>>>()?;
    let valid = || permitted(s, p, epoch);
    let mut stream =
        crate::auxiliary::open(s, &p.id, &p.fingerprint, FILES, valid).map_err(io::Error::other)?;
    let _active = Active::attach(stream.get_ref(), epoch)?;
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(300)))?;
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(10)))?;
    transfer::header(&mut stream, &list)?;
    for (path, item) in paths.iter().zip(&list) {
        transfer::send(&mut stream, path, item, valid)?;
    }
    let mut ack = [0];
    stream.read_exact(&mut ack)?;
    if ack != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}
pub(crate) fn receive(
    s: &AppState,
    id: &str,
    fp: &str,
    mut stream: TlsServerStream,
) -> io::Result<()> {
    let _guard = TRANSFER.try_lock().map_err(|_| io::ErrorKind::WouldBlock)?;
    let epoch = EPOCH.load(Ordering::Acquire);
    let p = s.store.sharing();
    let valid = || permitted(s, &p, epoch);
    if !p.matches(id, fp) || !valid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let _active = Active::attach(stream.get_ref(), epoch)?;
    let dir = inbox()?;
    let mut cb = SystemClipboard::new().ok();
    let before = cb.as_mut().and_then(|c| c.change_count().ok().flatten());
    drop(cb.take());
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))?;
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(5)))?;
    send_envelope(
        &mut stream,
        &Envelope::hello_caps(&s.identity.id, 0, macwinsync_core::now_ms(), FILES),
    )
    .map_err(io::Error::other)?;
    let list = transfer::offers(&mut stream)?;
    report("receiving");
    struct Pending;
    impl Drop for Pending {
        fn drop(&mut self) {
            if status() == "receiving" {
                report("failed")
            }
        }
    }
    let _pending = Pending;
    let mut paths = vec![];
    for item in list {
        if !valid() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        paths.push(transfer::receive(&mut stream, &dir, &item, valid)?);
    }
    if !valid() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    let copied = p.clipboard_files
        && before.is_some()
        && SystemClipboard::new().is_ok_and(|mut c| {
            c.change_count().ok().flatten() == before && c.set_files(&paths).is_ok()
        });
    report(if copied { "copied" } else { "received" });
    s.record_sync_received(id);
    stream.write_all(&[1])?;
    stream.flush()
}
pub(crate) fn bind(window: &tauri::WebviewWindow) {
    let state = window.state::<Arc<AppState>>().inner().clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
            suggest(state.clone(), paths.clone(), false)
        }
    });
}
#[tauri::command]
pub(crate) async fn drop_target(app: AppHandle) -> Result<(), String> {
    let s = app.state::<Arc<AppState>>();
    let prefs = s.store.sharing();
    if !prefs.files {
        return Err("Enable file sharing first".into());
    }
    if let Some(w) = app.get_webview_window("drop") {
        return w.close().map_err(|e| e.to_string());
    }
    let monitor = app
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .ok_or("Display unavailable")?;
    let scale = monitor.scale_factor();
    let pos = monitor.position().to_logical::<f64>(scale);
    let size = monitor.size().to_logical::<f64>(scale);
    let (w, h) = (164., 68.);
    let (x, y) = match prefs.side {
        1 => (0., (size.height - h) / 2.),
        2 => ((size.width - w) / 2., 26.),
        3 => ((size.width - w) / 2., size.height - h - 42.),
        _ => (size.width - w, (size.height - h) / 2.),
    };
    let window =
        tauri::WebviewWindowBuilder::new(&app, "drop", tauri::WebviewUrl::App("drop.html".into()))
            .title("MacWinSync")
            .inner_size(w, h)
            .position(pos.x + x, pos.y + y)
            .decorations(false)
            .always_on_top(true)
            .resizable(false)
            .focused(false)
            .build()
            .map_err(|e| e.to_string())?;
    bind(&window);
    Ok(())
}
