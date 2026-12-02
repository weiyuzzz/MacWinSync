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

async function refresh() {
  if (!invoke) return;
  try {
    const s = await invoke('get_status');
    document.getElementById('device').textContent =
      s.device_name + ' (' + s.device_id.slice(0, 8) + '…) — ' +
      (s.paused ? 'paused' : 'syncing');
    document.getElementById('paired').textContent =
      s.paired.length ? s.paired.join(', ') : 'none yet';
    document.getElementById('pause').textContent =
      s.paused ? 'Resume sync' : 'Pause sync';
    showCode(await invoke('show_pairing_code'));
  } catch (e) { /* status window is best-effort */ }
}

function showCode(code) {
  const el = document.getElementById('code');
  // NEW-5: an empty code means no pairing window is open — say so
  // instead of showing a dead code as if it were valid.
  el.textContent = code || '—— ——';
  el.style.fontSize = code ? '28px' : '16px';
}

document.getElementById('refresh').onclick = refresh;
document.getElementById('pause').onclick = async () => {
  if (!invoke) return;
  const s = await invoke('get_status');
  await invoke('set_paused', { paused: !s.paused });
  refresh();
};
document.getElementById('allow').onclick = async () => {
  if (!invoke) return;
  const code = await invoke('allow_pairing');
  showCode(code);
  document.getElementById('allow_result').textContent =
    'Pairing open for 60 seconds. The other device has 5 attempts.';
};
document.getElementById('pair').onclick = async () => {
  const ip = document.getElementById('ip').value.trim();
  const code = document.getElementById('code_in').value.trim();
  const out = document.getElementById('result');
  if (!invoke) { out.textContent = 'Tauri API unavailable.'; return; }
  try {
    const ok = await invoke('request_pairing', { ip, code });
    out.textContent = ok ? 'Paired. Clipboard sync is now active.'
                         : 'Pairing rejected (is the 60s window open on the other device?).';
    if (ok) refresh();
  } catch (e) { out.textContent = 'Pairing failed: ' + e; }
};
refresh();
