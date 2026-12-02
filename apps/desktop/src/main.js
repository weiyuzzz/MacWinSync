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

function shortId(id) { return id ? id.slice(0, 8) + '…' : '—'; }

function relTime(ms) {
  if (!ms) return 'never';
  const diff = Date.now() - ms;
  if (diff < 60_000) return 'just now';
  if (diff < 3_600_000) return Math.floor(diff / 60_000) + ' min ago';
  if (diff < 86_400_000) return Math.floor(diff / 3_600_000) + ' h ago';
  return Math.floor(diff / 86_400_000) + ' d ago';
}

function renderPaired(list) {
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
    meta.textContent = 'ID ' + shortId(d.id) + ' · ' + addr;
    left.appendChild(name);
    left.appendChild(meta);
    const right = document.createElement('div');
    right.className = 'st';
    const pill = document.createElement('span');
    pill.className = 'pill';
    pill.textContent = 'paired · ' + relTime(d.last_seen_ms);
    right.appendChild(pill);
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
    el('device_id').textContent = shortId(s.device_id);
    el('local_ips').textContent =
      s.local_addresses && s.local_addresses.length
        ? s.local_addresses.join(', ')
        : '—';
    el('sync_folder').textContent = s.sync_folder;
    const pill = el('device');
    pill.textContent = s.paused ? 'paused' : 'syncing';
    pill.classList.toggle('paused', !!s.paused);
    el('live_conn').textContent = String(s.live_connections ?? 0);
    el('pause').textContent = s.paused ? 'Resume sync' : 'Pause sync';
    renderPaired(s.paired || []);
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

el('refresh').onclick = refresh;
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
el('pair').onclick = async () => {
  const ip = el('ip').value.trim();
  const code = el('code_in').value.trim();
  const out = el('result');
  if (!invoke) { out.textContent = 'Tauri API unavailable.'; return; }
  try {
    const ok = await invoke('request_pairing', { ip, code });
    out.textContent = ok ? 'Paired. Clipboard sync is now active.'
                         : 'Pairing rejected (is the 60s window open on the other device?).';
    if (ok) refresh();
  } catch (e) { out.textContent = 'Pairing failed: ' + e; }
};
refresh();
// The pairing countdown ring ticks once a second; refresh() is cheap
// (two local invokes) and also keeps the paired list and status fresh.
setInterval(refresh, 1000);
