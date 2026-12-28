//! Temporary sessions and opt-in, certificate-pinned permissions are separate.
//! Only a previously established session can recover from transport loss.
use crate::state::AppState;
use macwinsync_core::transport::TlsServerStream;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[cfg(any(windows, target_os = "macos"))]
mod control;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(any(windows, target_os = "macos", test))]
mod send;
#[cfg(windows)]
mod windows;

pub(crate) const REQUEST: u32 = macwinsync_core::protocol::CAP_PROBE_ONLY | 0x40;
pub(crate) const RESUME: u32 = macwinsync_core::protocol::CAP_PROBE_ONLY | 0x80;
pub(crate) const AUTO: u32 = macwinsync_core::protocol::CAP_PROBE_ONLY | 0x100;
#[cfg(target_os = "macos")]
use mac as native;
use macwinsync_core::store::Sharing;
#[cfg(windows)]
use windows as native;
pub(crate) static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

// The input connection remains independent of file/clipboard traffic.
// Multiple lost pulses are tolerated. A dead peer must release control promptly.
#[cfg(any(windows, target_os = "macos", test))]
const LINK_TIMEOUT: Duration = Duration::from_millis(2400);

#[derive(Default)]
pub(crate) struct Gate {
    session: Mutex<Option<Arc<Ticket>>>,
    suspend_auto: AtomicBool,
}

pub(super) struct Ticket {
    id: String,
    fingerprint: String,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    swap: bool,
    expires: Instant,
    wall_expires: std::time::SystemTime,
    recovering: bool,
    prompting: bool,
    outbound: AtomicBool,
    interrupted: AtomicBool,
    stopped: AtomicBool,
    connected: AtomicBool,
    active: AtomicBool,
    socket: Mutex<Option<std::net::TcpStream>>,
}

impl Ticket {
    fn attach(&self, stream: &std::net::TcpStream) -> std::io::Result<()> {
        let mut socket = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        if !self.valid() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        *socket = Some(stream.try_clone()?);
        Ok(())
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        // Give the worker a chance to send a final stop frame. Reads are
        // bounded by LINK_TIMEOUT and no more events pass valid().
        if !self.connected.load(Ordering::Acquire) {
            self.interrupt();
        }
    }

    fn interrupt(&self) {
        self.interrupted.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    fn valid(&self) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && !self.interrupted.load(Ordering::Acquire)
            && (self.connected.load(Ordering::Acquire)
                || (Instant::now() < self.expires
                    && std::time::SystemTime::now() < self.wall_expires))
    }
}

#[derive(serde::Serialize, Clone, Debug)]
pub(crate) struct Status {
    id: String,
    phase: &'static str,
    outbound: bool,
}

impl Gate {
    fn current(&self) -> std::sync::MutexGuard<'_, Option<Arc<Ticket>>> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn stop(&self, id: Option<&str>) {
        let mut current = self.current();
        if let Some(t) = current.as_ref() {
            if id.is_none() || id == Some(&t.id) {
                t.stop();
                *current = None;
            }
        }
    }
    fn begin(&self, id: String, fingerprint: String, swap: bool) -> Result<Arc<Ticket>, String> {
        self.reserve(id, fingerprint, swap, false, false)
    }
    fn reserve(
        &self,
        id: String,
        fingerprint: String,
        swap: bool,
        prompting: bool,
        outbound: bool,
    ) -> Result<Arc<Ticket>, String> {
        let mut current = self.current();
        if current.as_ref().is_some_and(|t| {
            t.connected.load(Ordering::Acquire)
                || (t.valid()
                    && !(prompting
                        && t.recovering
                        && !t.outbound.load(Ordering::Acquire)
                        && t.id == id
                        && t.fingerprint == fingerprint))
        }) {
            return Err("Stop the current session first.".into());
        }
        let t = Self::fresh(id, fingerprint, swap, false, prompting);
        t.outbound.store(outbound, Ordering::Release);
        *current = Some(t.clone());
        Ok(t)
    }

    fn fresh(
        id: String,
        fingerprint: String,
        swap: bool,
        recovering: bool,
        prompting: bool,
    ) -> Arc<Ticket> {
        let window = Duration::from_secs(if recovering { 12 * 3600 } else { 60 });
        Arc::new(Ticket {
            recovering,
            prompting,
            outbound: AtomicBool::new(false),
            interrupted: AtomicBool::new(false),
            id,
            fingerprint,
            swap,
            expires: Instant::now() + window,
            wall_expires: std::time::SystemTime::now() + window,
            stopped: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            active: AtomicBool::new(false),
            socket: Mutex::default(),
        })
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn stop_if_current(&self, t: &Arc<Ticket>) {
        let mut slot = self.current();
        if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, t)) {
            t.stop();
            *slot = None;
        }
    }

    pub(crate) fn wake(&self) {
        if let Some(t) = self.current().as_ref() {
            if t.connected.load(Ordering::Acquire) {
                t.interrupt();
            } else if !t.recovering {
                t.stop();
            }
        }
    }

    // Called only after capture and the remote key/button guard have unwound.
    #[cfg(any(windows, target_os = "macos", test))]
    fn recover(&self, old: &Arc<Ticket>) -> Option<Arc<Ticket>> {
        let mut slot = self.current();
        if !Arc::ptr_eq(slot.as_ref()?, old) {
            return None;
        }
        if old.stopped.load(Ordering::Acquire) || !old.connected.load(Ordering::Acquire) {
            *slot = None;
            return None;
        }
        old.stop();
        let next = Self::fresh(
            old.id.clone(),
            old.fingerprint.clone(),
            old.swap,
            true,
            false,
        );
        next.outbound
            .store(old.outbound.load(Ordering::Acquire), Ordering::Release);
        *slot = Some(next.clone());
        Some(next)
    }
    #[cfg(any(windows, target_os = "macos", test))]
    fn claim(&self, id: &str, fp: &str, resume: bool) -> Option<Arc<Ticket>> {
        let current = self.current();
        let t = current.as_ref()?;
        if t.outbound.load(Ordering::Acquire)
            || t.prompting
            || t.recovering != resume
            || t.id != id
            || t.fingerprint != fp
            || !t.valid()
            || t.connected.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        Some(t.clone())
    }
    /// A pending invitation requires a live sync connection. Once claimed,
    /// the dedicated mutually authenticated stream has its own heartbeat.
    pub(crate) fn sync_lost(&self, id: &str) {
        let current = self.current();
        if let Some(t) = current.as_ref() {
            if t.id == id && !t.recovering && !t.connected.load(Ordering::Acquire) {
                t.stop();
            }
        }
    }

    pub(crate) fn status(&self) -> Option<Status> {
        let current = self.current();
        let t = current.as_ref().filter(|t| t.valid())?;
        Some(Status {
            id: t.id.clone(),
            outbound: t.outbound.load(Ordering::Acquire),
            phase: if t.active.load(Ordering::Acquire) {
                "active"
            } else if t.connected.load(Ordering::Acquire) {
                "ready"
            } else if t.prompting {
                "prompting"
            } else if t.recovering {
                "recovering"
            } else {
                "waiting"
            },
        })
    }
}

static EDIT: Mutex<()> = Mutex::new(());
pub(crate) fn forget(state: &AppState, id: &str) -> Result<(), String> {
    let _guard = EDIT.lock().unwrap_or_else(|e| e.into_inner());
    if state.store.sharing().id == id {
        state
            .store
            .save_sharing(&Sharing::default())
            .map_err(|e| e.to_string())?;
    }
    crate::handoff::cancel_handoff();
    state.input.stop(Some(id));
    Ok(())
}

#[tauri::command]
pub(crate) async fn configure_sharing(app: AppHandle, mut options: Sharing) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>();
    let _guard = EDIT.lock().unwrap_or_else(|e| e.into_inner());
    if options.id.is_empty() {
        options = Sharing::default()
    } else {
        if !state
            .paired_by_fingerprint(&options.fingerprint)
            .is_some_and(|p| p.id == options.id)
            || options.side > 3
            || options.dwell > 500
            || !(25..=300).contains(&options.speed)
        {
            return Err("Invalid device or settings".into());
        }
        if options.connect && options.allow {
            return Err("Choose one startup direction".into());
        }
    }
    state
        .store
        .save_sharing(&options)
        .map_err(|e| e.to_string())?;
    crate::handoff::cancel_handoff();
    if let Some(w) = app.get_webview_window("drop") {
        let _ = w.close();
    }
    state
        .input
        .suspend_auto
        .store(!options.allow, Ordering::Release);
    state.input.stop(None);
    Ok(())
}

#[tauri::command]
pub(crate) fn stop_input(app: AppHandle) {
    let state = app.state::<Arc<AppState>>();
    state.input.suspend_auto.store(true, Ordering::Release);
    state.input.stop(None);
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn startup(state: Arc<AppState>) {
    if !state.store.sharing().connect {
        return;
    }
    std::thread::spawn(move || {
        while !state.input.suspend_auto.load(Ordering::Acquire) {
            let prefs = state.store.sharing();
            if !prefs.connect || state.input.status().is_some() {
                break;
            }
            if !state.is_paused()
                && state.get_conn(&prefs.id).is_some()
                && launch(state.clone(), prefs.id.clone(), prefs.side, true).is_ok()
            {
                break;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

#[cfg(any(target_os = "macos", test))]
fn mac_permission_error(major: isize, minor: isize) -> &'static str {
    match (major, minor) {
        (..=26, _) => "accessibility",
        (27, 0..=2) => "device_control",
        _ => "app_protection",
    }
}

#[tauri::command]
pub(crate) async fn start_input(
    app: AppHandle,
    id: String,
    swap: bool,
    mac_left: bool,
    side: Option<u8>,
    control: Option<bool>,
) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    state.input.suspend_auto.store(true, Ordering::Release);
    #[cfg(any(windows, target_os = "macos"))]
    if control.unwrap_or(cfg!(windows)) {
        return tauri::async_runtime::spawn_blocking(move || {
            launch(state, id, side.unwrap_or(mac_left as u8), false)
        })
        .await
        .map_err(|e| e.to_string())?;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (side, mac_left, control);
    #[cfg(target_os = "macos")]
    mac::check_access(true)?;
    let peer = state
        .store
        .load_paired()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or("offline")?;
    let ticket = state.input.begin(id, peer.fingerprint, swap)?;
    if state.is_paused() || state.get_conn(&ticket.id).is_none() {
        ticket.stop();
        return Err("offline".into());
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn launch(state: Arc<AppState>, id: String, side: u8, auto: bool) -> Result<(), String> {
    if side > 3 {
        return Err("invalid_side".into());
    }
    #[cfg(target_os = "macos")]
    mac::check_access(!auto)?;
    #[cfg(windows)]
    if !native::allowed() {
        return Err("desktop_unavailable".into());
    }
    let peer = state
        .store
        .load_paired()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or("offline")?;
    let mut prefs = state.store.sharing();
    if !prefs.matches(&id, &peer.fingerprint) {
        if auto {
            return Err("offline".into());
        }
        prefs = Sharing::default();
    }
    prefs.side = side;
    let mut ticket = state
        .input
        .reserve(id, peer.fingerprint, prefs.swap, false, true)?;
    if state.is_paused()
        || state.get_conn(&ticket.id).is_none()
        || (auto && state.input.suspend_auto.load(Ordering::Acquire))
    {
        ticket.stop();
        return Err("offline".into());
    }
    let mut stream =
        dial(&state, &ticket, if auto { AUTO } else { REQUEST }).inspect_err(|_| ticket.stop())?;
    std::thread::spawn(move || loop {
        state.push_log("info", "Input link established".into());
        let result = send::run(stream, &ticket, side == 1, |t, p, tx| {
            control::capture(t, p, tx, &prefs)
        });
        if let Err(e) = result {
            state.push_log("warn", format!("Input link ended: {e}"));
        }
        let Some(next) = state.input.recover(&ticket) else {
            return;
        };
        ticket = next;
        let mut delay = 1;
        loop {
            std::thread::sleep(Duration::from_secs(delay));
            if !ticket.valid() || state.is_paused() {
                ticket.stop();
                return;
            }
            if state.get_conn(&ticket.id).is_some() && native::allowed() {
                if let Ok(s) = dial(&state, &ticket, RESUME) {
                    stream = s;
                    break;
                }
            }
            delay = (delay * 2).min(5);
        }
    });
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn dial(
    state: &AppState,
    t: &Ticket,
    caps: u32,
) -> Result<macwinsync_core::transport::TlsClientStream, String> {
    let stream = crate::auxiliary::open(state, &t.id, &t.fingerprint, caps, || t.valid())?;
    if state.is_paused() || state.get_conn(&t.id).is_none() {
        return Err("offline".into());
    }
    t.attach(stream.get_ref()).map_err(|e| e.to_string())?;
    t.connected.store(true, Ordering::Release);
    Ok(stream)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn receive(_: &AppState, _: &str, _: &str, _: TlsServerStream, _: u32) {}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn receive(state: &AppState, id: &str, fp: &str, stream: TlsServerStream, caps: u32) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
    let online = || !state.is_paused() && state.get_conn(id).is_some() && native::allowed();
    if !online() {
        return;
    }
    let gate = &state.input;
    let mut claim = if caps == AUTO {
        None
    } else {
        gate.claim(id, fp, caps == RESUME)
    };
    if claim.is_none() && matches!(caps, AUTO | REQUEST | RESUME) {
        let _guard = EDIT.lock().unwrap_or_else(|e| e.into_inner());
        let prefs = state.store.sharing();
        if prefs.allow && prefs.matches(id, fp) && !gate.suspend_auto.load(Ordering::Acquire) {
            if let Some(ticket) = gate.claim(id, fp, true) {
                claim = Some(ticket);
            } else if let Ok(ticket) = gate.reserve(id.into(), fp.into(), prefs.swap, true, false) {
                ticket.connected.store(true, Ordering::Release);
                claim = Some(ticket);
            }
        }
    }
    if claim.is_none() && caps == REQUEST {
        let Some(app) = APP.get() else { return };
        let Some(peer) = state.paired_by_fingerprint(fp) else {
            return;
        };
        let prefs = state.store.sharing();
        let swap = !prefs.matches(id, fp) || prefs.swap;
        let Ok(pending) = gate.reserve(id.into(), fp.into(), swap, true, false) else {
            return;
        };
        // Reserve the slot without making it claimable during the prompt.

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        app.dialog().message(format!(
            "请在 60 秒内确认。允许此设备控制本机（移动鼠标、输入和打开应用）并在断线后 12 小时内自动重连？\nConfirm within 60 seconds. Allow control of this computer and automatic reconnection for 12 hours after a disconnect?\n{}\n{}", peer.name, fp))
            .title("MacWinSync").buttons(MessageDialogButtons::OkCancel).show(move |answer| { let _ = tx.send(answer); });
        let accepted = rx
            .recv_timeout(pending.expires.saturating_duration_since(Instant::now()))
            .unwrap_or(false);
        if !accepted || Instant::now() >= pending.expires || !pending.valid() || !online() {
            pending.stop();
            return;
        }
        pending.connected.store(true, Ordering::Release);
        claim = Some(pending);
    }
    let Some(t) = claim else { return };
    if !online() || t.attach(stream.get_ref()).is_err() {
        gate.stop_if_current(&t);
        return;
    }
    state.push_log("info", "Input link accepted".into());
    let mut stream = stream;
    let result = native::receive(&state.identity.id, &t, &mut stream, caps);
    if t.stopped.load(Ordering::Acquire) {
        use std::io::Write;
        let _ = stream.write_all(&[2]).and_then(|_| stream.flush());
    }
    if caps == macwinsync_core::input::INPUT_V1 || state.is_paused() {
        t.stop();
    }
    if let Err(e) = result {
        state.push_log("info", format!("Input link ended: {e}"));
    }
    gate.recover(&t);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mac_privacy_settings_follow_os_version() {
        assert_eq!(mac_permission_error(26, 6), "accessibility");
        assert_eq!(mac_permission_error(27, 0), "device_control");
        assert_eq!(mac_permission_error(27, 2), "device_control");
        assert_eq!(mac_permission_error(27, 3), "app_protection");
    }

    #[test]
    fn recovery_requires_the_same_peer_and_a_live_session() {
        let g = Gate::default();
        let old = g.begin("a".into(), "fp".into(), true).unwrap();
        assert!(g.claim("a", "fp", true).is_none());
        g.claim("a", "fp", false).unwrap();
        g.wake();
        assert!(!old.valid());
        let next = g.recover(&old).unwrap();
        g.sync_lost("a");
        g.wake();
        assert_eq!(g.status().unwrap().phase, "recovering");
        assert!(g.claim("a", "fp", false).is_none());
        assert!(g.claim("b", "fp", true).is_none());
        assert!(g.claim("a", "wrong", true).is_none());
        assert!(g.claim("a", "fp", true).is_some());
        assert!(g.recover(&old).is_none());
        g.stop(None);
        assert!(g.recover(&next).is_none());
        assert!(g.status().is_none());
    }

    #[test]
    fn repeated_wakes_keep_only_one_grant() {
        let g = Gate::default();
        let mut ticket = g.begin("a".into(), "fp".into(), false).unwrap();
        for cycle in 0..10000 {
            let claimed = g.claim("a", "fp", cycle != 0).unwrap();
            assert!(Arc::ptr_eq(&ticket, &claimed));
            g.wake();
            g.sync_lost("a");
            let next = g.recover(&ticket).unwrap();
            assert!(!ticket.valid() && next.valid());
            assert!(g.recover(&claimed).is_none());
            ticket = next;
        }
        g.stop(None);
        assert!(g.status().is_none());
    }

    #[test]
    fn outbound_does_not_grant_inbound_control() {
        let g = Gate::default();
        let t = g
            .reserve("a".into(), "fp".into(), true, false, true)
            .unwrap();
        assert!(g.claim("a", "fp", false).is_none());
        t.connected.store(true, Ordering::Release);
        let recovery = g.recover(&t).unwrap();
        assert!(g.claim("a", "fp", true).is_none());
        assert!(g
            .reserve("a".into(), "fp".into(), true, true, false)
            .is_err());
        recovery.stop();
        assert!(g.recover(&recovery).is_none());
    }

    #[test]
    fn expired_recovery_cannot_be_claimed_or_extended_by_wake() {
        let g = Gate::default();
        let old = g.begin("a".into(), "fp".into(), false).unwrap();
        g.claim("a", "fp", false).unwrap();
        drop(g.recover(&old).unwrap());
        assert!(g
            .reserve("b".into(), "other".into(), true, true, false)
            .is_err());
        let mut slot = g.current();
        Arc::get_mut(slot.as_mut().unwrap()).unwrap().expires = Instant::now();
        drop(slot);
        g.wake();
        assert!(g.claim("a", "fp", true).is_none());
        assert!(g.status().is_none());
    }

    #[test]
    fn wall_deadline_limits_recovery_even_if_monotonic_time_pauses() {
        let g = Gate::default();
        let old = g
            .reserve("a".into(), "fp".into(), false, false, true)
            .unwrap();
        assert!(g.status().unwrap().outbound);
        old.connected.store(true, Ordering::Release);
        g.wake();
        drop(g.recover(&old).unwrap());
        assert!(g.status().unwrap().outbound);
        let mut slot = g.current();
        let ticket = Arc::get_mut(slot.as_mut().unwrap()).unwrap();
        assert!(!ticket.swap);
        ticket.wall_expires = std::time::SystemTime::now();
        drop(slot);
        assert!(g.status().is_none());
    }

    #[test]
    fn prompt_is_never_an_invitation() {
        let g = Gate::default();
        let pending = g
            .reserve("a".into(), "fp".into(), true, true, false)
            .unwrap();
        assert!(g.claim("a", "fp", false).is_none());
        assert!(g.claim("a", "fp", true).is_none());
        g.wake();
        assert!(!pending.valid());
    }

    #[test]
    fn expired_grant_cannot_be_claimed() {
        let gate = Gate::default();
        drop(gate.begin("a".into(), "fp".into(), true).unwrap());
        let mut slot = gate.current();
        Arc::get_mut(slot.as_mut().unwrap()).unwrap().expires = Instant::now();
        drop(slot);
        assert!(gate.status().is_none());
        assert!(gate.claim("a", "fp", false).is_none());
    }

    #[test]
    fn sync_reconnect_does_not_kill_authenticated_input() {
        let g = Gate::default();
        let pending = g.begin("test".into(), "fp".into(), true).unwrap();
        g.sync_lost("test");
        assert!(!pending.valid());
        let active = g.begin("test".into(), "fp".into(), true).unwrap();
        g.claim("test", "fp", false).unwrap();
        g.sync_lost("test");
        assert!(active.valid());
        g.stop(None);
        assert!(!active.valid());
    }

    #[test]
    fn single_use_and_revocation() {
        let gate = Gate::default();
        assert!(gate.claim("a", "fp", false).is_none());
        let old = gate.begin("a".into(), "fp".into(), true).unwrap();
        assert!(gate.claim("b", "fp", false).is_none());
        assert!(gate.claim("a", "wrong", false).is_none());
        assert!(gate.claim("a", "fp", false).is_some());
        assert!(gate.claim("a", "fp", false).is_none());
        gate.stop(Some("b"));
        assert!(old.valid());
        gate.stop(Some("a"));
        assert!(!old.valid());
        let new = gate.begin("a".into(), "fp".into(), false).unwrap();
        assert!(!old.valid() && new.valid());
        gate.stop(None);
        assert!(gate.status().is_none());
    }
}
