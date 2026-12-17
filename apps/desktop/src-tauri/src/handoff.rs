//! Opt-in clipboard transfers over an existing paired connection.
//! One outbound snapshot per desktop, one inbound batch per connection.
use crate::{
    logger::lock_or_recover,
    sender::send_envelope_timed,
    state::{AppState, SharedConn},
};
use macwinsync_core::{
    clipboard::{decode_png, encode_png, Clipboard, SystemClipboard},
    handoff::{Batch, Item, CHUNK},
    now_ms,
    protocol::{Envelope, MessageType as M, CAP_HANDOFF},
};
use serde::Serialize;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tauri::State;

#[derive(Debug, Default, Serialize, Clone)]
pub(crate) struct View {
    peer: String,
    automatic: bool,
    phase: String,
    items: Vec<Item>,
    done: usize,
    received: String,
    incoming: Vec<Item>,
    incoming_done: usize,
    incoming_active: bool,
    error: String,
}
#[derive(Default)]
pub(crate) struct Session {
    capable: HashSet<String>,
    view: View,
    active: Option<u64>,
    retry: Option<Arc<Batch>>,
}
impl Session {
    fn receipt(&mut self, peer: &str, id: u64, saved: bool) {
        if self.view.peer != peer || self.active != Some(id) {
            return;
        }
        if !saved {
            self.finish("failed", "Check the receiving device and its sync settings");
        } else if self.view.phase == "sent" {
            self.finish("saved", "");
        }
    }
    pub fn hello(&mut self, peer: &str, caps: u32) {
        if caps & CAP_HANDOFF != 0 {
            self.capable.insert(peer.into());
        } else {
            self.capable.remove(peer);
        }
    }
    pub fn forget(&mut self, peer: &str) {
        self.disconnected(peer);
        if self.view.peer == peer {
            self.view = View::default();
            self.retry = None;
        }
    }
    pub fn disconnected(&mut self, peer: &str) {
        self.capable.remove(peer);
        if self.view.peer == peer {
            self.view.incoming_active = false;
        }
        if self.view.peer == peer && self.active.is_some() {
            self.finish("failed", "Disconnected")
        }
    }
    fn finish(&mut self, phase: &str, error: &str) {
        self.view.phase = phase.into();
        self.view.error = error.into();
        self.active = None;
        if phase == "saved" {
            self.retry = None;
        }
    }
    pub fn selected(&self) -> String {
        self.view.peer.clone()
    }
    pub fn snapshot(&self) -> View {
        self.view.clone()
    }
    pub fn supports(&self, peer: &str) -> bool {
        self.capable.contains(peer)
    }
    pub fn automatic(&self) -> bool {
        self.view.automatic && !self.view.peer.is_empty()
    }
}
fn allowed(state: &AppState) -> bool {
    let p = state.pauses();
    !p.clipboard_paused() && !p.files_paused()
}
fn inbox(state: &AppState) -> PathBuf {
    state.store.dir().join("Inbox")
}
#[tauri::command]
pub(crate) fn open_inbox(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let path = inbox(&state);
    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    crate::commands::open_desktop_target(path.as_os_str())
}
#[tauri::command]
pub(crate) fn configure_handoff(
    state: State<'_, Arc<AppState>>,
    peer: String,
    automatic: bool,
) -> Result<(), String> {
    let mut s = state.handoff.lock().unwrap();
    if !peer.is_empty() && !s.supports(&peer) && (peer != s.view.peer || automatic) {
        return Err("Select an online v0.8 device".into());
    }
    if peer != s.view.peer {
        s.active = None;
        s.retry = None;
        s.view = View::default();
    }
    s.view.peer = peer;
    s.view.automatic = automatic && !s.view.peer.is_empty();
    Ok(())
}
#[tauri::command]
pub(crate) fn cancel_handoff(state: State<'_, Arc<AppState>>) {
    let mut s = state.handoff.lock().unwrap();
    if matches!(s.view.phase.as_str(), "preparing" | "sending") {
        s.finish("cancelled", "")
    }
}
#[tauri::command]
pub(crate) fn send_handoff(state: State<'_, Arc<AppState>>, retry: bool) -> Result<(), String> {
    launch(
        state.inner(),
        if retry {
            Source::Retry
        } else {
            Source::Clipboard
        },
    )
}
pub(crate) enum Source {
    Files(Vec<PathBuf>),
    Explicit(Vec<PathBuf>),
    Png(Vec<u8>),
    Clipboard,
    Retry,
}
fn prepare(source: Source) -> Result<Batch, String> {
    let result = match source {
        Source::Clipboard => {
            let mut clipboard = SystemClipboard::new().map_err(|e| e.to_string())?;
            if let Some(paths) = clipboard.files() {
                Batch::files(&paths)
            } else if let Some(image) = clipboard.get_image().map_err(|e| e.to_string())? {
                Batch::image(encode_png(&image).map_err(|e| e.to_string())?)
            } else {
                return Err("Copy files or an image first".into());
            }
        }
        Source::Explicit(paths) | Source::Files(paths) => Batch::files(&paths),
        Source::Png(png) => Batch::image(png),
        Source::Retry => unreachable!(),
    };
    result.map_err(|e| e.to_string())
}
pub(crate) fn launch(state: &Arc<AppState>, source: Source) -> Result<(), String> {
    launch_target(state, source, None)
}
pub(crate) fn launch_target(
    state: &Arc<AppState>,
    source: Source,
    expected: Option<&str>,
) -> Result<(), String> {
    if !allowed(state) {
        return Err("Resume both sync channels".into());
    }
    if let Source::Files(paths) = &source {
        if paths.iter().any(|p| p.starts_with(inbox(state))) {
            return Ok(());
        }
    }
    let id = state.next_file_seq();
    let (peer, previous) = {
        let mut s = state.handoff.lock().unwrap();
        if expected.is_some_and(|id| id != s.view.peer) {
            return Err("Selected device changed".into());
        }
        if !s.supports(&s.view.peer) {
            return Err("Select an online v0.8 device".into());
        }
        if s.active.is_some() {
            return Err("A handoff is in progress".into());
        }
        if matches!(source, Source::Files(_) | Source::Png(_)) && !s.automatic() {
            return Err("Automatic handoff disabled".into());
        }
        let previous = if matches!(source, Source::Retry) {
            Some(s.retry.clone().ok_or("No snapshot to retry")?)
        } else {
            None
        };
        s.retry = None;
        s.active = Some(id);
        s.view.phase = "preparing".into();
        s.view.done = 0;
        s.view.items.clear();
        s.view.error.clear();
        (s.view.peer.clone(), previous)
    };
    let state = state.clone();
    std::thread::spawn(move || {
        let result = previous
            .map(Ok)
            .unwrap_or_else(|| prepare(source).map(Arc::new))
            .and_then(|batch| transmit(&state, &peer, id, batch));
        if let Err(e) = result {
            let mut s = state.handoff.lock().unwrap();
            if s.active == Some(id) {
                s.finish("failed", &e)
            }
        }
    });
    Ok(())
}
fn frame(state: &AppState, id: u64, kind: M) -> Envelope {
    let mut env = Envelope::hello(&state.identity.id, id, now_ms());
    env.msg_type = kind;
    env
}
fn write(state: &AppState, conn: &SharedConn, env: &Envelope) -> Result<(), String> {
    let mut guard = lock_or_recover(conn, "handoff connection", &state.file_logger);
    send_envelope_timed(&mut guard, env, None)
        .0
        .map_err(|e| e.to_string())
}
fn transmit(state: &AppState, peer: &str, id: u64, batch: Arc<Batch>) -> Result<(), String> {
    {
        let mut s = state.handoff.lock().unwrap();
        if s.active != Some(id) {
            return Ok(());
        }
        s.view.items = batch.manifest.items.clone();
        s.view.phase = "sending".into();
        s.retry = Some(batch.clone());
    }
    let conn = state.get_conn(peer).ok_or("Device offline")?;
    let mut start = frame(state, id, M::HandoffStart);
    start.text = Some(serde_json::to_string(&batch.manifest).map_err(|e| e.to_string())?);
    if !allowed(state) || state.handoff.lock().unwrap().active != Some(id) {
        return Err("Paused".into());
    }
    if let Err(error) = write(state, &conn, &start) {
        state.drop_conn(peer, &conn);
        return Err(error);
    }
    for (i, chunk) in batch.bytes().chunks(CHUNK).enumerate() {
        if !allowed(state) || state.handoff.lock().unwrap().active != Some(id) {
            let _ = write(state, &conn, &frame(state, id, M::HandoffCancel));
            return Err("Interrupted".into());
        }
        let data = batch
            .chunk_frame(&state.identity.id, id, i * CHUNK)
            .map_err(|e| e.to_string())?;
        if let Err(error) = write(state, &conn, &data) {
            state.drop_conn(peer, &conn);
            return Err(error);
        }
        let mut s = state.handoff.lock().unwrap();
        if s.active == Some(id) {
            s.view.done += chunk.len();
        }
    }
    if !allowed(state) || state.handoff.lock().unwrap().active != Some(id) {
        let _ = write(state, &conn, &frame(state, id, M::HandoffCancel));
        return Err("Interrupted".into());
    }
    // Hold the stream until the phase is visible to its reader. An immediate
    // receipt must not overtake the final write.
    let result = {
        let mut stream = lock_or_recover(&conn, "handoff connection", &state.file_logger);
        if state.handoff.lock().unwrap().active != Some(id) {
            return Ok(());
        }
        let result = send_envelope_timed(&mut stream, &frame(state, id, M::HandoffEnd), None).0;
        let mut s = state.handoff.lock().unwrap();
        if result.is_ok() && s.active == Some(id) {
            s.view.phase = "sent".into();
        }
        result
    };
    if let Err(error) = result {
        state.drop_conn(peer, &conn);
        return Err(error.to_string());
    }
    for _ in 0..150 {
        std::thread::sleep(Duration::from_millis(100));
        if state.handoff.lock().unwrap().active != Some(id) {
            return Ok(());
        }
    }
    Err("Save unconfirmed".into())
}

#[derive(Default)]
pub(crate) struct Receiver(Option<(u64, Batch, Option<u64>)>);
impl Receiver {
    pub fn handle(
        &mut self,
        state: &AppState,
        peer: &str,
        env: &Envelope,
        clipboard: &mut SystemClipboard,
    ) -> Option<Envelope> {
        let id = env.seq;
        {
            let mut s = state.handoff.lock().unwrap();
            if env.msg_type == M::HandoffSaved || env.msg_type == M::HandoffRejected {
                s.receipt(peer, id, env.msg_type == M::HandoffSaved);
                return None;
            }
            if s.view.peer != peer || !s.supports(peer) {
                self.0 = None;
                return (env.msg_type == M::HandoffStart)
                    .then(|| frame(state, id, M::HandoffRejected));
            }
        }
        let reject = || {
            state.handoff.lock().unwrap().view.incoming_active = false;
            Some(frame(state, id, M::HandoffRejected))
        };
        if !allowed(state) {
            state.handoff.lock().unwrap().view.incoming_active = false;
            self.0 = None;
            return (env.msg_type == M::HandoffStart || env.msg_type == M::HandoffEnd)
                .then(|| frame(state, id, M::HandoffRejected));
        }
        if env.msg_type == M::HandoffStart {
            self.0 = None;
            let Some(batch) = env
                .text
                .as_deref()
                .filter(|s| s.len() < 1024 * 1024)
                .and_then(|s| serde_json::from_str(s).ok())
                .and_then(|m| Batch::receive(m).ok())
            else {
                return reject();
            };
            {
                let mut s = state.handoff.lock().unwrap();
                s.view.incoming = batch.manifest.items.clone();
                s.view.incoming_done = 0;
                s.view.incoming_active = true;
                s.view.received.clear();
            }
            self.0 = Some((id, batch, clipboard.change_count().ok().flatten()));
            return None;
        }
        let (active, batch, _) = self.0.as_mut()?;
        if *active != id {
            return None;
        }
        if env.msg_type == M::HandoffChunk {
            if batch.apply_chunk(env).is_err() {
                self.0 = None;
                return reject();
            }
            state.handoff.lock().unwrap().view.incoming_done = batch.bytes().len();
            return None;
        }
        let (_, batch, before) = self.0.take()?;
        if env.msg_type != M::HandoffEnd {
            state.handoff.lock().unwrap().view.incoming_active = false;
            return None;
        }
        let root = inbox(state);
        if root.starts_with(
            lock_or_recover(&state.file_engine, "file engine", &state.file_logger).root(),
        ) {
            return reject();
        }
        let Ok(paths) = batch.save(&root) else {
            return reject();
        };
        let image = batch.manifest.image.then(|| decode_png(batch.bytes()));
        let unchanged = before.is_some() && before == clipboard.change_count().ok().flatten();
        let applied = unchanged
            && allowed(state)
            && state.handoff.lock().unwrap().view.peer == peer
            && match image {
                Some(Ok(img)) => clipboard.set_image(img).is_ok(),
                Some(Err(_)) => false,
                None => clipboard.set_files(&paths),
            };
        if applied {
            state.rebaseline_clipboard.store(true, Ordering::SeqCst)
        }
        let mut session = state.handoff.lock().unwrap();
        session.view.incoming_active = false;
        session.view.received = if applied { "ready" } else { "inbox" }.into();
        Some(frame(state, id, M::HandoffSaved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_peers_disconnect_and_late_receipts() {
        let mut session = Session::default();
        session.hello("a", 0);
        assert!(!session.supports("a"));
        session.hello("a", CAP_HANDOFF);
        assert!(session.supports("a"));
        session.view.peer = "a".into();
        session.active = Some(5);
        session.view.phase = "sent".into();
        session.receipt("b", 5, true);
        session.receipt("a", 4, true);
        assert_eq!(session.active, Some(5));
        session.disconnected("a");
        assert!(!session.supports("a"));
        session.receipt("a", 5, true);
        assert_eq!(session.view.phase, "failed");
        session.hello("a", CAP_HANDOFF);
        session.active = Some(6);
        session.view.phase = "sent".into();
        session.receipt("a", 6, true);
        assert_eq!(session.view.phase, "saved");
        session.forget("a");
        assert!(session.view.peer.is_empty());
    }
}
