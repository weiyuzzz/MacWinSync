//! Desktop is the only owner of the pairing list and live transports.
use crate::{
    handoff::{self, Source},
    sender::send_envelope_timed,
    state::AppState,
};
use macwinsync_core::{
    cli::{Reply, Request, Server},
    clipboard::{Clipboard, SystemClipboard},
    now_ms,
    paths::{self, Mapping},
    protocol::{Envelope, MAX_CLIPBOARD_TEXT_BYTES},
};
use std::sync::Arc;
use tauri::State;

#[tauri::command]
pub(crate) fn get_mappings(state: State<'_, Arc<AppState>>) -> Result<Vec<Mapping>, String> {
    paths::load(state.store.dir()).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn save_mappings(
    state: State<'_, Arc<AppState>>,
    maps: Vec<Mapping>,
) -> Result<(), String> {
    state.store.save_mappings(&maps).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn read_path(state: State<'_, Arc<AppState>>) -> Reply {
    let mut clipboard = SystemClipboard::new().map_err(|e| e.to_string())?;
    let text = clipboard
        .get_text()
        .map_err(|e| e.to_string())?
        .ok_or("Copy a text path first")?;
    let to = if cfg!(windows) { "windows" } else { "mac" };
    paths::convert(&get_mappings(state)?, &text, to).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn set_cli_enabled(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<(), String> {
    let mut server = state.cli.lock().unwrap();
    if enabled && server.is_none() {
        let weak = Arc::downgrade(state.inner());
        *server = Some(
            Server::start(state.store.dir(), move |request| {
                let state = weak.upgrade().ok_or("Desktop closed")?;
                dispatch(&state, request)
            })
            .map_err(|e| e.to_string())?,
        );
    } else if !enabled {
        *server = None;
    }
    Ok(())
}

fn dispatch(state: &Arc<AppState>, request: Request) -> Reply {
    let pauses = state.pauses();
    let peer = match &request {
        Request::Status => {
            let selected = state.handoff.lock().unwrap().selected();
            return Ok(serde_json::json!({
                "clipboard_paused": pauses.clipboard_paused(),
                "files_paused": pauses.files_paused(),
                "selected": selected,
                "queued": state.outbox_depth.load(std::sync::atomic::Ordering::Relaxed),
            })
            .to_string());
        }
        Request::Devices => {
            let peers = state.store.load_paired().map_err(|e| e.to_string())?;
            let rows:Vec<_> = peers.iter().map(|p| {
                let online=state.get_conn(&p.id).is_some();
                let handoff=state.handoff.lock().unwrap().supports(&p.id);
                serde_json::json!({"id":p.id, "name":p.name, "online":online, "handoff":handoff})
            }).collect();
            return serde_json::to_string_pretty(&rows).map_err(|e| e.to_string());
        }
        Request::Paste => {
            if pauses.clipboard_paused() {
                return Err("Clipboard paused".into());
            }
            return SystemClipboard::new()
                .and_then(|mut c| c.get_text())
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "No clipboard text".into());
        }
        Request::Send { peer, .. } | Request::Clipboard { peer } | Request::Copy { peer, .. } => {
            peer.clone()
        }
    };
    if pauses.clipboard_paused() {
        return Err("Clipboard paused".into());
    }
    if peer.is_empty() || state.handoff.lock().unwrap().selected() != peer {
        return Err("Choose this exact device in Files first".into());
    }
    if !state
        .store
        .load_paired()
        .map_err(|e| e.to_string())?
        .iter()
        .any(|p| p.id == peer)
    {
        return Err("Unpaired device".into());
    }
    let conn = state.get_conn(&peer).ok_or("Device offline")?;
    let source = match request {
        Request::Copy { text, .. } => {
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Err("Invalid clipboard text length".into());
            }
            let env = Envelope::clipboard_text(
                &state.identity.id,
                state.next_file_seq(),
                now_ms(),
                &text,
            );
            let result = {
                let mut stream = conn.lock().map_err(|_| "Connection unavailable")?;
                if state.pauses().clipboard_paused()
                    || state.handoff.lock().unwrap().selected() != peer
                {
                    return Err("Target or pause state changed".into());
                }
                send_envelope_timed(&mut stream, &env, None).0
            };
            if let Err(e) = result {
                state.drop_conn(&peer, &conn);
                return Err(e.to_string());
            }
            state.record_sync_sent(&peer);
            return Ok("Text sent".into());
        }
        Request::Clipboard { .. } => Source::Clipboard,
        Request::Send { paths, .. } => {
            if paths.is_empty() || paths.len() > 256 || paths.iter().any(|p| !p.is_absolute()) {
                return Err("Expected 1–256 absolute paths".into());
            }
            Source::Explicit(paths)
        }
        _ => unreachable!(),
    };
    handoff::launch_target(state, source, Some(&peer))?;
    Ok("Queued. Check Files for transfer progress and save confirmation.".into())
}
