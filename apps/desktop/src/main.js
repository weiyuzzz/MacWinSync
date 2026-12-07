// MacWinSync status window logic (external file: the CSP in
// tauri.conf.json is `default-src 'self'`, so inline scripts are blocked
// — see NEW-2).
//
// Invoke path: `window.__TAURI_INTERNALS__.invoke` is injected by the
// Tauri webview itself; `window.__TAURI__.core.invoke` is the same API
// exposed when `app.withGlobalTauri` is true. Either works; prefer the
// internals object so the page does not depend on the global injection.
const invoke =
  window.__TAURI_INTERNALS__?.invoke ??
  window.__TAURI__?.core?.invoke ??
  null;

const RING_CIRCUMFERENCE = 213.6; // 2 * PI * 34
const PAIRING_WINDOW_SECONDS = 60;

function el(id) { return document.getElementById(id); }

function relTime(ms) {
  if (!ms) return 'never';
  const diff = Date.now() - ms;
  if (diff < 60_000) return 'just now';
  if (diff < 3_600_000) return Math.floor(diff / 60_000) + ' min ago';
  if (diff < 86_400_000) return Math.floor(diff / 3_600_000) + ' h ago';
  return Math.floor(diff / 86_400_000) + ' d ago';
}

let lastPaired = [];
let lastReconnecting = false;
// Device id awaiting a second click ("Remove" → "Confirm?"). Deleting a
// pairing is not undoable (the pinned certificate is gone), so the
// button asks once more instead of firing on a stray click.
let pendingRemove = null;
// Current auto-start state, from the last get_status poll. The toggle
// button flips this value.
let autoStart = { value: false };

async function removePeer(id) {
  if (!invoke) return;
  try {
    await invoke('remove_peer', { id });
    el('peer_result').textContent =
      'Device removed. Its certificate is gone — pair it again to reconnect.';
  } catch (e) {
    el('peer_result').textContent = 'Could not remove device: ' + e;
  }
  await refresh();
}

function renderPaired(list, reconnecting) {
  lastPaired = list;
  lastReconnecting = !!reconnecting;
  const box = el('paired_list');
  box.textContent = '';
  if (!list.length) {
    const p = document.createElement('p');
    p.className = 'muted';
    p.textContent = 'No paired devices yet — pair one below.';
    box.appendChild(p);
    return;
  }
  for (const d of list) {
    const row = document.createElement('div');
    row.className = 'peer';
    const left = document.createElement('div');
    const name = document.createElement('div');
    name.className = 'name';
    name.textContent = d.name;
    const meta = document.createElement('div');
    meta.className = 'meta';
    const addr = d.addresses && d.addresses.length
      ? d.addresses.join(', ')
      : 'address unknown';
    const fp = d.fingerprint ? ' · fp ' + d.fingerprint.slice(0, 16) : '';
    meta.textContent = 'ID ' + d.id + ' · ' + addr +
      ' · last seen ' + relTime(d.last_seen_ms) + fp;
    const sync = document.createElement('div');
    sync.className = 'meta';
    sync.textContent = d.last_sync_ms
      ? 'last sync: ' + d.last_sync_kind + ' ' + relTime(d.last_sync_ms)
      : 'last sync: never';
    // Clipboard queue wait (Round 2, #36): how long a paste sat in
    // the outbox behind file traffic before it was written. Only
    // shown once a clipboard item was actually sent to this peer.
    if (d.clipboard_wait_ms) {
      sync.textContent += ' · clipboard wait ' + d.clipboard_wait_ms + ' ms';
    }
    left.appendChild(name);
    left.appendChild(meta);
    left.appendChild(sync);
    const right = document.createElement('div');
    right.className = 'st';
    const pill = document.createElement('span');
    // Four states: reconnecting after a wake (Phase 1, #1), a live
    // connection, reachable but idle, or unreachable. No timestamps
    // in the pill.
    if (reconnecting) {
      pill.className = 'pill';
      pill.textContent = 'Reconnecting';
    } else if (d.connected) {
      pill.className = 'pill ok';
      pill.textContent = 'Online';
    } else if (d.reachable) {
      pill.className = 'pill';
      pill.textContent = 'Idle';
    } else {
      pill.className = 'pill bad';
      pill.textContent = 'Offline';
    }
    right.appendChild(pill);
    const remove = document.createElement('button');
    remove.className = pendingRemove === d.id ? 'link armed' : 'link';
    remove.textContent = pendingRemove === d.id ? 'Confirm delete' : 'Remove';
    remove.title = 'Forget this device: removes the pairing and its certificate';
    remove.addEventListener('click', () => {
      if (pendingRemove === d.id) {
        pendingRemove = null;
        removePeer(d.id);
        return;
      }
      pendingRemove = d.id;
      setTimeout(() => {
        if (pendingRemove === d.id) {
          pendingRemove = null;
          renderPaired(lastPaired, lastReconnecting);
        }
      }, 5000);
      renderPaired(lastPaired, lastReconnecting);
    });
    right.appendChild(remove);
    row.appendChild(left);
    row.appendChild(right);
    box.appendChild(row);
  }
}

function renderRing(secondsLeft, code) {
  const ring = el('ring');
  const active = !!code && secondsLeft > 0;
  ring.classList.toggle('hidden', !active);
  if (!active) return;
  el('ring_seconds').textContent = String(secondsLeft);
  el('ring_arc').style.strokeDashoffset =
    String(RING_CIRCUMFERENCE * (1 - secondsLeft / PAIRING_WINDOW_SECONDS));
}

async function refresh() {
  if (!invoke) return;
  try {
    const s = await invoke('get_status');
    el('device_name').textContent = s.device_name;
    // Header version comes from the backend (tauri.conf.json via
    // get_status), never a hardcoded string — index.html used to say
    // "v0.2" for every build.
    if (s.version) el('app_version').textContent = 'v' + s.version + ' · Mac ↔ Windows clipboard + file sync';
    el('device_id').textContent = s.device_id;
    el('local_ips').textContent =
      s.local_addresses && s.local_addresses.length
        ? s.local_addresses.join(', ')
        : '—';
    el('sync_folder').textContent = s.sync_folder;
    const folderIn = el('folder_in');
    // Don't clobber what the user is typing.
    if (document.activeElement !== folderIn) folderIn.value = s.sync_folder;
    const pill = el('device');
    // Status state machine, highest priority first: paused, queued
    // work, recent activity, online devices, not paired, offline.
    // The online count is the number of paired devices with recent
    // activity (recency-based `connected` from the backend, v0.3.0)
    // — not the live-connection count: a sync 10 s ago with zero
    // live connections must not read "Syncing", and queued work with
    // no peer must not either. `s.connections` is only a diagnostic
    // (live sockets), shown on the linked-peers line.
    const online = (s.paired || []).filter((d) => d.connected).length;
    const lastSync = s.last_sync_ms || 0;
    // Phase 1, #1: a wake recovery is in progress — say so instead
    // of showing a stale Online/Offline.
    if (s.reconnecting) {
      pill.textContent = 'Waking up… reconnecting';
      pill.className = 'pill';
    } else if (s.paused) {
      pill.textContent = 'Paused';
      pill.className = 'pill paused';
    } else if ((s.queued || 0) > 0 && online > 0) {
      pill.textContent = 'Syncing · ' + s.queued + ' queued';
      pill.className = 'pill';
    } else if (lastSync && Date.now() - lastSync < 30000 && online > 0) {
      pill.textContent = 'Syncing';
      pill.className = 'pill';
    } else if (online > 0) {
      pill.textContent = 'Idle · ' + online + (online > 1 ? ' devices online' : ' device online');
      pill.className = 'pill ok';
    } else if (!(s.paired || []).length) {
      pill.textContent = 'Not paired';
      pill.className = 'pill';
    } else {
      pill.textContent = 'Offline';
      pill.className = 'pill bad';
    }
    el('linked_peers').textContent = online + ' / ' + (s.paired || []).length + ' · ' + (s.connections ?? 0) + ' live';
    el('file_count').textContent = String(s.file_count ?? 0);
    el('files_synced').textContent = String(s.files_synced ?? 0);
    // Files sent vs saved by the peer (Round 2, #36): "sent" is a
    // FileDone written, "saved" is the peer's FileAck confirming the
    // commit — a file that only left this machine reads sent > saved.
    el('files_sent_saved').textContent =
      String(s.files_sent ?? 0) + ' / ' + String(s.files_saved ?? 0);
    // File conflicts (Phase 2, #4): count + latest conflict file,
    // so a simultaneous edit is visible without reading the log.
    el('file_conflicts').textContent =
      (s.conflict_count ?? 0) > 0
        ? s.conflict_count +
          (s.latest_conflict ? ' · latest: ' + s.latest_conflict.conflict_path : '')
        : 'None';
    // Clipboard outbox drops (Phase 3, #11): copies lost while the
    // peer was offline and the per-peer outbox (10) was full. The
    // count is shown so a lost copy is visible without reading the
    // log; the latest unsent copy is kept and resent after restart.
    const dropped = s.clipboard_dropped ?? 0;
    el('clipboard_dropped').textContent = String(dropped);
    el('clipboard_outbox_state').textContent =
      dropped > 0
        ? dropped +
          (dropped === 1 ? ' clipboard copy was' : ' clipboard copies were') +
          ' dropped because the outbox was full while the peer was offline. See the log for details; the latest unsent copy is kept and resent after restart.'
        : '';
    el('pause').textContent = s.paused ? 'Resume sync' : 'Pause sync';
    // Auto-start (v0.4): state comes from the backend (settings.json,
    // synced with the OS entry on startup and by the toggle).
    autoStart.value = !!s.auto_start;
    el('auto_start_state').textContent = autoStart.value ? 'On' : 'Off';
    el('toggle_autostart').textContent =
      autoStart.value ? 'Disable auto-start' : 'Enable auto-start';
    // History privacy (Phase 2, Issue #5): settings + the
    // suspected-secret drop count since start, from get_status.
    // Don't clobber the retention field while the user is typing.
    el('history_paused').checked = !!s.history_paused;
    el('history_filter_secrets').checked = !!s.history_filter_secrets;
    // Round 2, #39: offline-recovery settings, from get_status.
    el('offline_clipboard_recovery').checked = !!s.offline_clipboard_recovery;
    el('pending_filter_secrets').checked = !!s.pending_filter_secrets;
    const retentionIn = el('history_retention_hours');
    if (document.activeElement !== retentionIn) {
      retentionIn.value = String(s.history_retention_hours ?? 0);
    }
    const secretsDropped = s.history_secret_dropped ?? 0;
    el('history_privacy_state').textContent =
      (s.history_paused ? 'History recording is paused. ' : '') +
      (secretsDropped > 0
        ? secretsDropped + (secretsDropped === 1 ? ' suspected secret was' : ' suspected secrets were') +
          ' not recorded since start.'
        : 'No suspected secrets dropped since start.');
    // File logging (Phase 0, Issue #3): when the log file could not
    // be opened, say so — otherwise the empty log path looks like
    // "no logs yet" and a user has no way to know diagnostics are
    // memory-only.
    if (s.log_file_enabled === false) {
      el('log_path').textContent =
        'File logging disabled — diagnostics are kept in memory only (could not open log file).';
    }
    renderPaired(s.paired || [], !!s.reconnecting);
    const code = await invoke('show_pairing_code');
    showCode(code);
    renderRing(s.pairing_seconds_left || 0, code);
  } catch (e) { /* status window is best-effort */ }
}

function showCode(code) {
  const elCode = el('code');
  // NEW-5: an empty code means no pairing window is open — say so
  // instead of showing a dead code as if it were valid.
  elCode.textContent = code || '—— ——';
  elCode.style.fontSize = code ? '30px' : '16px';
}

el('toggle_autostart').onclick = async () => {
  if (!invoke) return;
  const out = el('autostart_result');
  try {
    const enabled = await invoke('set_auto_start', { enabled: !autoStart.value });
    out.textContent = enabled
      ? 'Auto-start enabled: the app launches at login.'
      : 'Auto-start disabled.';
    refresh();
  } catch (e) { out.textContent = 'Could not change auto-start: ' + e; }
};
el('refresh').onclick = async () => {
  if (!invoke) return;
  // Refresh re-probes every peer right now; the result arrives
  // through the 1 s status poll below.
  try { await invoke('refresh_peer_status'); } catch (e) { /* best-effort */ }
  refresh();
};
el('pause').onclick = async () => {
  if (!invoke) return;
  const s = await invoke('get_status');
  await invoke('set_paused', { paused: !s.paused });
  refresh();
};
el('allow').onclick = async () => {
  if (!invoke) return;
  const code = await invoke('allow_pairing');
  showCode(code);
  el('allow_result').textContent =
    'Pairing open for 60 seconds. The other device has 5 attempts.';
  refresh();
};
el('change_folder').onclick = async () => {
  if (!invoke) return;
  const path = el('folder_in').value.trim();
  const out = el('folder_result');
  try {
    const resolved = await invoke('set_sync_folder', { path });
    out.textContent = 'Sync folder changed to ' + resolved +
      '. Existing files were not moved; folder sync (v0.2) will use the new location.';
    refresh();
  } catch (e) { out.textContent = 'Could not change folder: ' + e; }
};
el('browse_folder').onclick = async () => {
  if (!invoke) return;
  const out = el('folder_result');
  try {
    const resolved = await invoke('pick_sync_folder');
    el('folder_in').value = resolved;
    out.textContent = 'Sync folder changed to ' + resolved +
      '. Existing files were not moved; folder sync (v0.2) will use the new location.';
    refresh();
  } catch (e) {
    // Cancelling the dialog is not an error worth showing.
    if (String(e) !== 'no folder selected') {
      out.textContent = 'Could not change folder: ' + e;
    }
  }
};
el('pair').onclick = async () => {
  const ip = el('ip').value.trim();
  const code = el('code_in').value.trim();
  const out = el('result');
  if (!invoke) { out.textContent = 'Tauri API unavailable.'; return; }
  try {
    // Round 2, #35: the peer's fingerprint, authenticated by the TLS
    // handshake — the user compares it with the fingerprint shown on
    // the other device before trusting the pairing (TOFU with a
    // human check). A rejection carries the peer's reason, e.g. a
    // fingerprint change.
    const res = await invoke('request_pairing', { ip, code });
    if (res.accepted) {
      out.textContent = 'Paired. Clipboard sync is now active. ' +
        'Peer fingerprint: ' + res.fingerprint +
        ' — check it matches the fingerprint shown on the other device.';
    } else if (res.reason) {
      out.textContent = 'Pairing rejected: ' + res.reason;
    } else {
      out.textContent = 'Pairing rejected (is the 60s window open on the other device?).';
    }
    if (res.accepted) refresh();
  } catch (e) { out.textContent = 'Pairing failed: ' + e; }
};
refresh();
// Round 2, #35: this device's certificate fingerprint, shown next to
// the pairing code — the other device compares it with the fingerprint
// its pairing attempt reports. Fetched once, not on every poll: it
// never changes within a run (a regenerated identity restarts the app).
(async () => {
  if (!invoke) return;
  try {
    el('own_fingerprint').textContent = await invoke('get_own_fingerprint');
  } catch (e) { /* best-effort: pairing still works without it */ }
})();
// Poll by self-scheduling, not setInterval (v0.2.1): if one poll ever
// stalls, the next tick is scheduled only after it finishes, so
// invokes can never pile up on the main thread and wedge the UI.
// The pairing countdown ring ticks once a second; refresh() is cheap
// (two local invokes) and also keeps the paired list and status fresh.
function scheduleRefresh() { setTimeout(async () => { await refresh(); scheduleRefresh(); }, 1000); }
scheduleRefresh();

// The log view polls separately: newest first, max 200 entries kept.
async function refreshLogs() {
  if (!invoke) return;
  try {
    const logs = await invoke('get_logs');
    const box = el('log_list');
    box.textContent = '';
    if (!logs.length) {
      const p = document.createElement('p');
      p.className = 'muted';
      p.textContent = 'No logs yet.';
      box.appendChild(p);
      return;
    }
    for (const e of logs.slice().reverse()) {
      const row = document.createElement('div');
      row.className = 'log-row';
      const time = document.createElement('span');
      time.className = 'log-time';
      time.textContent = new Date(e.ts_ms).toLocaleTimeString();
      const level = document.createElement('span');
      level.className = 'log-level ' + e.level;
      level.textContent = e.level;
      const msg = document.createElement('span');
      msg.className = 'log-msg';
      msg.textContent = e.message;
      row.appendChild(time);
      row.appendChild(level);
      row.appendChild(msg);
      box.appendChild(row);
    }
  } catch (e) { /* status window is best-effort */ }
}
el('clear_logs').onclick = async () => {
  if (!invoke) return;
  try { await invoke('clear_logs'); } catch (e) { /* best-effort */ }
  refreshLogs();
};
// The in-app list is only the newest 200 entries; the file on disk is the
// full history, so show its path and offer to reveal it.
async function showLogPath() {
  if (!invoke) return;
  try {
    const p = await invoke('get_log_path');
    if (p) el('log_path').textContent = 'File: ' + p;
  } catch (e) { /* best-effort */ }
}
el('open_log').onclick = async () => {
  if (!invoke) return;
  const out = el('log_path');
  try { await invoke('open_log_file'); }
  catch (e) { out.textContent = 'Could not open log file: ' + e; }
};
showLogPath();
refreshLogs();
// Same self-scheduling poll as refresh() (v0.2.1): never overlap.
function scheduleLogs() { setTimeout(async () => { await refreshLogs(); scheduleLogs(); }, 2000); }
scheduleLogs();

// Clipboard history (v0.4): newest first, at most 20 rows shown.
// The backend caps the list at 100 entries; the view carries no
// image payload, only the preview/size, so polling stays cheap.
async function refreshHistory() {
  if (!invoke) return;
  try {
    const entries = await invoke('get_history');
    const box = el('history_list');
    box.textContent = '';
    if (!entries.length) {
      const p = document.createElement('p');
      p.className = 'muted';
      p.textContent = 'No history yet.';
      box.appendChild(p);
      return;
    }
    for (const e of entries.slice(0, 20)) {
      const row = document.createElement('div');
      row.className = 'hist';
      const left = document.createElement('div');
      const preview = document.createElement('div');
      preview.className = 'preview';
      preview.textContent = e.preview;
      const meta = document.createElement('div');
      meta.className = 'meta';
      meta.textContent = e.kind + ' · ' + e.size_kb + ' KB · ' +
        (e.source === 'local' ? 'this device' : 'from peer') + ' · ' +
        relTime(e.ts_ms);
      left.appendChild(preview);
      left.appendChild(meta);
      const right = document.createElement('div');
      right.className = 'st';
      const copy = document.createElement('button');
      copy.className = 'link';
      copy.textContent = 'Copy';
      copy.title = 'Put this back on the clipboard (syncs to the peer)';
      copy.addEventListener('click', async () => {
        const out = el('history_result');
        try {
          await invoke('apply_history', { id: e.id });
          out.textContent = 'Copied to clipboard.';
        } catch (err) { out.textContent = 'Could not copy: ' + err; }
      });
      right.appendChild(copy);
      row.appendChild(left);
      row.appendChild(right);
      box.appendChild(row);
    }
  } catch (e) { /* status window is best-effort */ }
}
el('clear_history').onclick = async () => {
  if (!invoke) return;
  try {
    await invoke('clear_history');
    el('history_result').textContent = 'History cleared.';
  } catch (e) {
    // Round 2, #39: the clear now reports failure instead of
    // silently succeeding — say so, and that the entries may
    // return after a restart.
    el('history_result').textContent =
      'Could not clear history: ' + e + ' — entries may return after a restart.';
  }
  refreshHistory();
};
// History privacy (Phase 2, Issue #5): the three settings behind the
// history card. Each writes settings.json through the backend; the
// 1 s status poll renders the stored value back into the controls.
el('history_paused').onchange = async () => {
  if (!invoke) return;
  const out = el('history_privacy_result');
  try {
    const paused = await invoke('set_history_paused', { paused: el('history_paused').checked });
    out.textContent = paused
      ? 'History recording paused: new clips will not be saved.'
      : 'History recording resumed.';
    refresh();
  } catch (e) { out.textContent = 'Could not change history setting: ' + e; refresh(); }
};
el('history_filter_secrets').onchange = async () => {
  if (!invoke) return;
  const out = el('history_privacy_result');
  try {
    const enabled = await invoke('set_history_filter_secrets', { enabled: el('history_filter_secrets').checked });
    out.textContent = enabled
      ? 'Secret filter on: suspected passwords/tokens will not be recorded.'
      : 'Secret filter off: suspected passwords/tokens will be recorded.';
    refresh();
  } catch (e) { out.textContent = 'Could not change history setting: ' + e; refresh(); }
};
el('history_retention_hours').onchange = async () => {
  if (!invoke) return;
  const out = el('history_privacy_result');
  const hours = Math.max(0, Math.floor(Number(el('history_retention_hours').value) || 0));
  try {
    await invoke('set_history_retention_hours', { hours });
    out.textContent = hours === 0
      ? 'History retention: entries never expire.'
      : 'History retention: entries older than ' + hours + 'h will expire.';
    refresh();
  } catch (e) { out.textContent = 'Could not change history setting: ' + e; refresh(); }
};
// Offline clipboard recovery (Round 2, Issue #39): separate from
// history — pausing history never silently changes offline
// behaviour, and vice versa.
el('offline_clipboard_recovery').onchange = async () => {
  if (!invoke) return;
  const out = el('history_privacy_result');
  try {
    const enabled = await invoke('set_offline_clipboard_recovery', { enabled: el('offline_clipboard_recovery').checked });
    out.textContent = enabled
      ? 'Offline recovery on: copies made with no peer reachable will be re-sent after a restart.'
      : 'Offline recovery off: copies made with no peer reachable will be lost on restart.';
    refresh();
  } catch (e) { out.textContent = 'Could not change history setting: ' + e; refresh(); }
};
el('pending_filter_secrets').onchange = async () => {
  if (!invoke) return;
  const out = el('history_privacy_result');
  try {
    const enabled = await invoke('set_pending_filter_secrets', { enabled: el('pending_filter_secrets').checked });
    out.textContent = enabled
      ? 'Pending secret filter on: suspected passwords/tokens will not be saved for offline recovery.'
      : 'Pending secret filter off: suspected passwords/tokens will be saved for offline recovery.';
    refresh();
  } catch (e) { out.textContent = 'Could not change history setting: ' + e; refresh(); }
};
refreshHistory();
function scheduleHistory() { setTimeout(async () => { await refreshHistory(); scheduleHistory(); }, 2000); }
scheduleHistory();
