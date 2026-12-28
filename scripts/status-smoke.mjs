// Keep the CI entry point dependency-free. Playwright covers actual DOM,
// input behavior and native-dialog contracts in scripts/preview/visual.mjs.
import assert from 'node:assert/strict';
import { peerStatus, syncStatus } from '../apps/desktop/src/status.mjs';
import { overview, devices, files } from '../apps/desktop/src/pages/sync.mjs';
import { settings, privacy, about } from '../apps/desktop/src/pages/settings.mjs';
import { createUpdates } from '../apps/desktop/src/updates.mjs';
import { clipboard, logs } from '../apps/desktop/src/pages/library.mjs';
import { installPreview } from './preview/fixture.mjs';

function node(tag) {
  return {
    tag, children: [], attrs: {},
    setAttribute(key, value) { this.attrs[key] = value; },
    addEventListener() {},
    append(...children) { this.children.push(...children); },
  };
}

// Rendering uses only text nodes, elements, attributes, and listeners.
globalThis.document = { createElement: node, createElementNS: (_, tag) => node(tag) };
globalThis.window = {};
installPreview();
const { invoke } = window.__TAURI__.core;
const now = Date.now();
const s = await invoke('get_status');
const history = { data: await invoke('get_history') };
const events = { data: await invoke('get_logs') };
const ctx = {
  updates: createUpdates({ invoke, listen: window.__TAURI__.event.listen }, () => {}),
  t: en => en, s, state: syncStatus(s), heading: (title, description) => [title, description],
  history, logs: events, when: () => '10:42', preferences: { theme: 'system', language: 'system' },
  filters: { clipboard: '', logs: '', level: 'all' },
};

function elements(input) {
  if (Array.isArray(input)) return input.flatMap(elements);
  if (input && typeof input === 'object') return [input, ...input.children.flatMap(elements)];
  return [];
}

function content(input) {
  if (Array.isArray(input)) return input.map(content).join(' ');
  if (input && typeof input === 'object') return content(input.children);
  return typeof input === 'string' ? input : '';
}

assert.equal(syncStatus(s), 'ready');
assert.equal(syncStatus({ ...s, queued: 3 }), 'syncing');
assert.equal(syncStatus({ ...s, paused: true, reconnecting: true }), 'paused');
assert.equal(syncStatus({ ...s, reconnecting: true }), 'reconnecting');
assert.equal(syncStatus({ ...s, paired: [] }), 'unpaired');
assert.equal(syncStatus({ ...s, paired: [{ reachable: true }] }), 'reachable');
assert.equal(syncStatus({ ...s, paired: [{ checked_at_ms: now }] }), 'offline');
assert.equal(syncStatus({ ...s, queued: 3, paired: [{}] }), 'unknown');
assert.equal(peerStatus(s.paired[0], false), 'online');
assert.equal(peerStatus(s.paired[1], false), 'offline');

const map = content(overview(ctx));
assert.match(map, /MacBook Pro.*Studio PC.*Travel laptop.*Sync channels/);
assert.doesNotMatch(map, /local-device|192\.168|Certificate/);
assert.match(content(devices(ctx)), /Office workstation/);
assert.match(content(files(ctx)), /Files sent.*6.*Confirmed saved by peers.*5.*Individual file status is unknown/);
assert.match(content(files({ ...ctx, folderHealth: 'permission' })), /cannot read this folder/);
assert.doesNotMatch(content(files(ctx)), /All files synced/i);

assert.match(content(clipboard(ctx)), /Today.*Release checklist.*Yesterday.*Meeting notes/);
assert.equal(elements(clipboard(ctx)).filter(el => el.tag === 'canvas').length, 1);
assert.doesNotMatch(content(clipboard({ ...ctx, filters: { ...ctx.filters, clipboard: 'checklist' } })), /Meeting notes/);
assert.match(content(logs({ ...ctx, filters: { ...ctx.filters, level: 'warn' } })), /did not respond/);
assert.match(content(settings(ctx)), /General.*Sync.*Privacy & security.*Advanced.*About/);
assert.match(content(about(ctx)), /Check for updates/);
await ctx.updates.check();
assert.match(content(about(ctx)), /No newer stable/);
window.preview.fail('check_update', 'Offline');
await ctx.updates.check();
assert.match(content(about(ctx)), /Could not check.*Retry/);
window.preview.update = '1.2.0';
await Promise.all([ctx.updates.check(), ctx.updates.check()]);
assert.equal(window.preview.calls.filter(([name]) => name === 'check_update').length, 3);
assert.match(content(about(ctx)), /1\.2\.0.*Download and install/);
assert(!window.preview.calls.some(([name]) => name === 'install_update'));
window.preview.installFailure = 'signature';
await Promise.all([ctx.updates.install(), ctx.updates.install()]);
assert.deepEqual(window.preview.calls.filter(([name]) => name === 'install_update'),
  [['install_update', { version: '1.2.0' }]]);
assert.match(content(about(ctx)), /Signature verification failed/);
assert.deepEqual(elements(privacy(ctx)).filter(el => el.attrs.role === 'switch').map(el => el.attrs['data-focus']),
  ['set_history_paused', 'set_history_filter_secrets', 'set_offline_clipboard_recovery', 'set_pending_filter_secrets']);
console.log('Status and page smoke checks passed');
