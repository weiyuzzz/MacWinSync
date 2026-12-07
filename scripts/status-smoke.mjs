// Status-window smoke test (Round 2, Issue #42).
//
// `node --check` only proves main.js parses. It does not catch a
// runtime error on the load path — a renamed element id, a call on
// an undefined value, a render branch that throws for one status
// shape. This harness loads main.js in a vm with a stubbed DOM and
// a fake Tauri `invoke`, drives the real `refresh()` /
// `refreshLogs()` / `refreshHistory()` render path, and asserts on
// what was actually rendered. `refresh()` swallows its own errors
// (the status window is best-effort), so "it did not throw" proves
// nothing — the assertions on rendered text are the test: if a
// render branch throws, the elements stay empty and the assertions
// fail.
//
// Run: `node scripts/status-smoke.mjs` (also in CI, job
// `status-js-smoke`, and in the release workflow's `js-syntax` job).
// Exit 0 on pass, 1 with the failing assertion on stderr.

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import path from 'node:path';

const ROOT = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const MAIN_JS = path.join(ROOT, 'apps', 'desktop', 'src', 'main.js');

let failures = 0;
function check(name, cond, detail = '') {
  if (cond) {
    console.log(`ok: ${name}`);
  } else {
    failures += 1;
    console.error(`FAIL: ${name}${detail ? ` — ${detail}` : ''}`);
  }
}

// --- Stub DOM -------------------------------------------------------
// A plain-object element: arbitrary property assignment works
// (`onclick = ...`, `textContent = ...`), `appendChild` records
// children so the test can count rendered rows, `classList` /
// `style` accept the calls the page makes. `getElementById` returns
// one stable element per id, so the test can read back what the
// render wrote.
function makeElement(id) {
  // `textContent = ''` clears the children, like a real DOM node —
  // the render functions rely on it (`box.textContent = ''` before
  // re-rendering the list), so the stub must too, or a second render
  // would double the rows.
  const el = {
    _id: id,
    _children: [],
    _text: '',
    get textContent() {
      return this._text;
    },
    set textContent(v) {
      this._text = v;
      if (v === '') this._children = [];
    },
    value: '',
    checked: false,
    className: '',
    style: {},
    classList: { add() {}, remove() {}, toggle() {} },
    appendChild(child) {
      this._children.push(child);
      return child;
    },
    addEventListener() {},
    removeEventListener() {},
    setAttribute() {},
    getAttribute() {
      return null;
    },
  };
  return el;
}

const elements = new Map();
function el(id) {
  if (!elements.has(id)) elements.set(id, makeElement(id));
  return elements.get(id);
}

const documentStub = {
  getElementById: (id) => el(id),
  createElement: () => makeElement('created'),
  activeElement: null,
};

// --- Fake Tauri invoke ----------------------------------------------
const NOW = Date.now();
const pairedOnline = {
  id: 'peer-1',
  name: 'MacBook',
  addresses: ['192.168.1.5'],
  fingerprint: 'abcdef0123456789',
  connected: true,
  reachable: true,
  last_seen_ms: NOW - 5000,
  last_sync_ms: NOW - 5000,
  last_sync_kind: 'clipboard',
  clipboard_wait_ms: 120,
};
const pairedOffline = { ...pairedOnline, connected: false, reachable: false };

// First get_status: one online peer, recent sync. Later calls return
// the offline shape, so the test exercises both pill branches.
let statusCalls = 0;
function statusPayload() {
  statusCalls += 1;
  const paired = statusCalls === 1 ? [pairedOnline] : [pairedOffline];
  return {
    device_name: 'TestMac',
    version: '0.4.2',
    device_id: 'device-1',
    local_addresses: ['192.168.1.5'],
    sync_folder: '/tmp/MacWinSync',
    paired,
    reconnecting: false,
    paused: false,
    queued: 0,
    last_sync_ms: statusCalls === 1 ? NOW - 5000 : 0,
    connections: statusCalls === 1 ? 1 : 0,
    file_count: 3,
    files_synced: 10,
    files_sent: 8,
    files_saved: 8,
    conflict_count: 0,
    latest_conflict: null,
    clipboard_dropped: 0,
    auto_start: true,
    history_paused: false,
    history_filter_secrets: true,
    offline_clipboard_recovery: true,
    pending_filter_secrets: true,
    history_retention_hours: 72,
    history_secret_dropped: 0,
    log_file_enabled: true,
    pairing_seconds_left: 42,
  };
}

async function fakeInvoke(cmd, args) {
  switch (cmd) {
    case 'get_status':
      return statusPayload();
    case 'show_pairing_code':
      return '123-456';
    case 'get_own_fingerprint':
      return 'AA:BB:CC';
    case 'get_history':
      return [
        {
          id: 'h1',
          preview: 'hello',
          kind: 'text',
          size_kb: 1,
          source: 'local',
          ts_ms: NOW - 1000,
        },
        {
          id: 'h2',
          preview: 'screenshot.png',
          kind: 'image',
          size_kb: 120,
          source: 'peer',
          ts_ms: NOW - 2000,
        },
      ];
    case 'get_logs':
      return [
        { ts_ms: NOW - 1000, level: 'info', message: 'started' },
        { ts_ms: NOW - 2000, level: 'warn', message: 'slow peer' },
      ];
    case 'get_log_path':
      return '/tmp/macwinsync.log';
    default:
      return undefined;
  }
}

// --- Load main.js ---------------------------------------------------
const code = readFileSync(MAIN_JS, 'utf8');
const sandbox = {
  console,
  // The page self-schedules its polls with setTimeout; the harness
  // drives refresh() explicitly instead, so timers are no-ops —
  // otherwise the process would never exit.
  setTimeout: () => 0,
  clearTimeout: () => {},
  setInterval: () => 0,
  clearInterval: () => {},
  document: documentStub,
  window: { __TAURI_INTERNALS__: { invoke: fakeInvoke } },
};
vm.createContext(sandbox);
try {
  vm.runInContext(code, sandbox, { filename: 'main.js' });
} catch (e) {
  console.error(`FAIL: main.js threw at load: ${e.stack || e}`);
  process.exit(1);
}

// Let the load-time async work (refresh(), refreshLogs(),
// refreshHistory(), the fingerprint fetch) settle. That first
// refresh() is the online shape (status call #1); assert on it
// before driving the offline shape below.
await new Promise((r) => setTimeout(r, 50));

check('device name rendered', el('device_name').textContent === 'TestMac', el('device_name').textContent);
check(
  'version rendered from backend',
  el('app_version').textContent.includes('v0.4.2'),
  el('app_version').textContent,
);
check(
  'online pill',
  el('device').textContent === 'Syncing' || el('device').textContent.startsWith('Idle'),
  el('device').textContent,
);
check(
  'paired list has one row',
  el('paired_list')._children.length === 1,
  `got ${el('paired_list')._children.length}`,
);
check(
  'paired row shows the peer name',
  el('paired_list')._children[0]._children[0]._children[0].textContent === 'MacBook',
);
check('pairing code rendered', el('code').textContent === '123-456', el('code').textContent);
check('ring countdown rendered', el('ring_seconds').textContent === '42', el('ring_seconds').textContent);
check(
  'own fingerprint rendered',
  el('own_fingerprint').textContent === 'AA:BB:CC',
  el('own_fingerprint').textContent,
);
check('file counts rendered', el('file_count').textContent === '3', el('file_count').textContent);

// Drive the logs / history render path explicitly (they already
// ran at load; a second run proves the functions are callable and
// re-render the same rows).
await sandbox.refreshLogs();
await sandbox.refreshHistory();
check(
  'history rendered (2 rows)',
  el('history_list')._children.length === 2,
  `got ${el('history_list')._children.length}`,
);
check(
  'logs rendered (2 rows)',
  el('log_list')._children.length === 2,
  `got ${el('log_list')._children.length}`,
);

// Second status shape (status call #2): the peer went offline —
// the pill must say so, and the paired row must show Offline.
await sandbox.refresh();
check('offline pill', el('device').textContent === 'Offline', el('device').textContent);

if (failures > 0) {
  console.error(`${failures} smoke assertion(s) failed`);
  process.exit(1);
}
console.log('status smoke test passed');
