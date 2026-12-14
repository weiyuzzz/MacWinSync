//! An input grant belongs to one live pairing, never stored or replayed.
//! UI, pause, wake, removal and connection loss all revoke the same ticket.
use crate::state::AppState;
use macwinsync_core::transport::TlsServerStream;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(any(windows, test))]
mod send;
#[cfg(windows)]
mod windows;

// The input connection remains independent of file/clipboard traffic.
// Multiple lost pulses are tolerated. A dead peer must release control promptly.
#[cfg(any(windows, target_os = "macos", test))]
const LINK_TIMEOUT: Duration = Duration::from_millis(2400);

#[derive(Default)]
pub(crate) struct Gate(Mutex<Option<Arc<Ticket>>>);

pub(super) struct Ticket {
    id: String,
    fingerprint: String,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    swap: bool,
    expires: Instant,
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
        if let Some(socket) = self.socket.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    fn valid(&self) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && (self.connected.load(Ordering::Acquire) || Instant::now() < self.expires)
    }
}

#[derive(serde::Serialize, Clone, Debug)]
pub(crate) struct Status {
    id: String,
    phase: &'static str,
}

impl Gate {
    fn current(&self) -> std::sync::MutexGuard<'_, Option<Arc<Ticket>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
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
        let mut current = self.current();
        if current.as_ref().is_some_and(|t| t.valid()) {
            return Err("Stop the current session first.".into());
        }
        let t = Arc::new(Ticket {
            id,
            fingerprint,
            swap,
            expires: Instant::now() + Duration::from_secs(60),
            stopped: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            active: AtomicBool::new(false),
            socket: Mutex::default(),
        });
        *current = Some(t.clone());
        Ok(t)
    }
    #[cfg(any(target_os = "macos", test))]
    fn claim(&self, id: &str, fp: &str) -> Option<Arc<Ticket>> {
        let current = self.current();
        let t = current.as_ref()?;
        if t.id != id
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
            if t.id == id && !t.connected.load(Ordering::Acquire) {
                t.stop();
            }
        }
    }

    pub(crate) fn status(&self) -> Option<Status> {
        let current = self.current();
        let t = current.as_ref().filter(|t| t.valid())?;
        Some(Status {
            id: t.id.clone(),
            phase: if t.active.load(Ordering::Acquire) {
                "active"
            } else if t.connected.load(Ordering::Acquire) {
                "ready"
            } else {
                "waiting"
            },
        })
    }
}

#[tauri::command]
pub(crate) fn stop_input(app: AppHandle) {
    app.state::<Arc<AppState>>().input.stop(None);
}

#[tauri::command]
pub(crate) async fn start_input(
    app: AppHandle,
    id: String,
    swap: bool,
    mac_left: bool,
) -> Result<(), String> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    let peer = state
        .store
        .load_paired()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or("Pair this device first.")?;
    #[cfg(target_os = "macos")]
    if !mac::allowed() {
        return Err("accessibility".into());
    }
    if !cfg!(any(windows, target_os = "macos")) {
        return Err("Unsupported platform".into());
    }
    let ticket = state.input.begin(id, peer.fingerprint, swap)?;
    if state.is_paused() || state.get_conn(&ticket.id).is_none() {
        ticket.stop();
        return Err("offline".into());
    }
    #[cfg(windows)]
    {
        let stream = crate::auxiliary::open(
            &state,
            &ticket.id,
            &ticket.fingerprint,
            macwinsync_core::input::INPUT_V1,
            || ticket.valid(),
        )
        .inspect_err(|_| ticket.stop())?;
        if !ticket.valid() {
            return Err("offline".into());
        }
        ticket.attach(stream.get_ref()).map_err(|e| {
            ticket.stop();
            e.to_string()
        })?;
        ticket.connected.store(true, Ordering::Release);
        std::thread::spawn(move || {
            state.push_log("info", "Input link established (Windows)".into());
            let start = Instant::now();
            let result = send::run(stream, &ticket, mac_left, |t, p, tx| {
                windows::capture(t, p, tx, |message| state.push_log("info", message.into()))
            });
            ticket.stop();
            if let Err(e) = result {
                state.push_log(
                    "warn",
                    format!(
                        "Input ended after {:.1}s: {e}",
                        start.elapsed().as_secs_f64()
                    ),
                );
            }
        });
    }
    #[cfg(not(windows))]
    let _ = mac_left;
    Ok(())
}

pub(crate) fn receive(_state: &AppState, _id: &str, _fp: &str, _stream: TlsServerStream) {
    #[cfg(target_os = "macos")]
    if let Some(t) = _state.input.claim(_id, _fp) {
        if !_state.is_paused()
            && _state.get_conn(_id).is_some()
            && mac::allowed()
            && t.attach(_stream.get_ref()).is_ok()
        {
            _state.push_log("info", "Input link established (Mac)".into());
            let start = Instant::now();
            let result = mac::receive(&_state.identity.id, &t, _stream);
            let reason = match result {
                _ if !t.valid() => "local stop".into(),
                Ok(()) => "session closed".into(),
                Err(e) => e.to_string(),
            };
            _state.push_log(
                "info",
                format!(
                    "Input ended after {:.1}s: {reason}",
                    start.elapsed().as_secs_f64()
                ),
            );
        }
        t.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_grant_cannot_be_claimed() {
        let gate = Gate::default();
        drop(gate.begin("a".into(), "fp".into(), true).unwrap());
        let mut slot = gate.current();
        Arc::get_mut(slot.as_mut().unwrap()).unwrap().expires = Instant::now();
        drop(slot);
        assert!(gate.status().is_none());
        assert!(gate.claim("a", "fp").is_none());
    }

    #[test]
    fn sync_reconnect_does_not_kill_authenticated_input() {
        let g = Gate::default();
        let pending = g.begin("test".into(), "fp".into(), true).unwrap();
        g.sync_lost("test");
        assert!(!pending.valid());
        let active = g.begin("test".into(), "fp".into(), true).unwrap();
        g.claim("test", "fp").unwrap();
        g.sync_lost("test");
        assert!(active.valid());
        g.stop(None);
        assert!(!active.valid());
    }

    #[test]
    fn single_use_and_revocation() {
        let gate = Gate::default();
        assert!(gate.claim("a", "fp").is_none());
        let old = gate.begin("a".into(), "fp".into(), true).unwrap();
        assert!(gate.claim("b", "fp").is_none());
        assert!(gate.claim("a", "wrong").is_none());
        assert!(gate.claim("a", "fp").is_some());
        assert!(gate.claim("a", "fp").is_none());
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
