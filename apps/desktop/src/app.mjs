import { canSend } from './pages/handoff.mjs';
import { connectIpc } from './ipc.mjs';
import { applyPreferences, preferences, savePreference } from './preferences.mjs';
import { syncStatus, transferring } from './status.mjs';
import { overview, devices, files } from './pages/sync.mjs';
import { clipboard, logs } from './pages/library.mjs';
import { about, privacy, settings } from './pages/settings.mjs';
import { button, empty, h, notice } from './ui/dom.mjs';
import { icon } from './ui/icons.mjs';
import { createDialogs } from './ui/dialogs.mjs';
import { createThumbnails } from './ui/images.mjs';

const ipc = connectIpc(window.__TAURI__);
const systemTheme = matchMedia('(prefers-color-scheme: dark)');
let language = applyPreferences(systemTheme);
const t = (en, zh) => language === 'zh' ? zh : en;
const when = (ms, options = { dateStyle: 'medium', timeStyle: 'short' }) =>
  new Intl.DateTimeFormat(document.documentElement.lang, options).format(ms);

const pages = { overview, devices, files, clipboard, settings, privacy, logs, about };
const primary = Object.keys(pages).slice(0, 5);
const secondary = ['privacy', 'logs', 'about'];
const filters = { clipboard: '', logs: '', level: 'all' };
const resources = { clipboard: {}, logs: {}, files: {} };
const resourceCommands = { clipboard: 'get_history', logs: 'get_logs', files: 'get_sync_folder_health' };
let current = 'overview';
let previous = 'settings';
let snapshot;
let offerCopyTest = false;
let dismissedImage = 0;
let lastError;
let busy = false;
let revision = 0;
let wantTrayCode = false;
let polling;
let lastSnapshotKey;
let toastTimer;
let signature;
let pageRenderKey;
let settingsBusy = false;

const nav = h('nav', { class: 'nav' });
const foot = h('div', { class: 'sidebar-footer' });
const main = h('main', { id: 'main', class: 'main', tabindex: '-1' });
const toast = h('div', { class: 'toast', role: 'status', 'aria-live': 'polite' });
const skip = h('a', { class: 'skip-link', href: '#main' });
const shell = h('div', { class: 'shell' }, h('aside', { class: 'sidebar' },
  h('div', { class: 'brand' }, h('span', { class: 'brand-mark' }, icon('brand', 20)),
    h('span', { class: 'brand-name' }, 'MacWinSync')), nav, foot), main);
document.getElementById('app').append(skip, shell, toast);
const thumbnails = createThumbnails(ipc, main);
let logPath;
const dialogs = createDialogs(ipc, () => nav.querySelector('[aria-current]'));

function renderShell() {
  const labels = [t('Overview', '概览'), t('Devices', '设备'), t('Files', '文件同步'),
    t('Clipboard', '剪贴板'), t('Settings', '设置')];
  const selected = secondary.includes(current) ? 'settings' : current;
  const key = language + selected;
  skip.textContent = t('Skip to content', '跳转到内容');
  nav.setAttribute('aria-label', t('Main navigation', '主导航'));
  if (key !== pageRenderKey) {
    pageRenderKey = key;
    nav.replaceChildren(...primary.map((page, index) => h('button', {
      type: 'button', class: 'nav-button', 'aria-current': page === selected ? 'page' : null,
      'aria-label': labels[index], title: labels[index], onclick: () => go(page),
    }, icon(page, 17), h('span', { class: 'nav-label' }, labels[index]))));
  }
  const name = foot.firstElementChild;
  if (snapshot && (name?.textContent !== snapshot.device_name || foot.lastElementChild?.textContent !== t('This device', '本机'))) {
    foot.replaceChildren(h('strong', { class: 'ellipsis', title: snapshot.device_name }, snapshot.device_name),
      h('small', {}, t('This device', '本机')));
  }
}

function showMessage(text, failed = false) {
  clearTimeout(toastTimer);
  const dialog = document.querySelector('dialog[open]');
  if (dialog) {
    const destination = dialog.querySelector('.dialog-feedback');
    destination.replaceChildren(notice(text, failed ? 'error' : 'info'));
    return;
  }
  toast.replaceChildren(notice(text, failed ? 'error' : 'info'));
  toastTimer = setTimeout(() => toast.replaceChildren(), failed ? 9000 : 4500);
}

async function copy(value) {
  try {
    await navigator.clipboard.writeText(value);
    showMessage(t('Copied to clipboard.', '已复制到剪贴板。'));
  } catch {
    try {
      await ipc.invoke('copy_technical_text', { text: value });
      showMessage(t('Copied to clipboard.', '已复制到剪贴板。'));
    } catch (error) {
      showMessage(t('Could not copy. ', '无法复制。') + String(error), true);
    }
  }
}

function go(page) {
  if (page === current) {
    main.querySelector('h1')?.focus();
    return;
  }
  if (secondary.includes(page) && !secondary.includes(current)) previous = current;
  current = page;
  clearTimeout(toastTimer);
  toast.replaceChildren();
  render();
  if (page === 'logs' && !logPath) {
    void ipc.invoke('get_log_path').then(path => {
      logPath = path;
      if (current === 'logs') render();
    }).catch(() => {});
  }
  main.scrollTop = 0;
  main.querySelector('h1')?.focus({ preventScroll: true });
  void refreshResource();
}

function heading(title, description, controls) {
  return h('header', { class: 'heading' },
    h('div', {}, h('h1', { tabindex: '-1', 'data-focus': 'page-heading' }, title), description && h('p', {}, description)), controls);
}

function context() {
  return {
    t, s: lastError ? null : snapshot, state: snapshot && syncStatus(snapshot), heading, go, when, copy, run,
    busy: busy || settingsBusy, preferences, filters, history: resources.clipboard, logs: resources.logs,
    folderHealth: resources.files.data, logPath,
    filter(key, value) { filters[key] = value; render(); },
    prefer(key, value) {
      try {
        savePreference(key, value);
        language = applyPreferences(systemTheme);
      } catch (error) { showMessage(t('Could not save preference. ', '无法保存偏好。') + String(error), true); }
      signature = null;
      render();
    },
    panel: () => dialogs.panel(context()),
    mappings: () => dialogs.mappings(context()),
    pathPreview: () => dialogs.pathPreview(context()),
    add: () => dialogs.pair(context()),
    showCode: () => dialogs.pair(context(), 'generate'),
    offerCopyTest,
    finishTest() { offerCopyTest = false; render(); },
    dismissImage() { dismissedImage = snapshot.oversized_image_ms; render(); },
    connect: peer => dialogs.pair(context(), 'connect', peer),
    detail: peer => {
      if (snapshot && !lastError) dialogs.detail(context(), peer && snapshot.paired.find(live => live.id === peer.id));
    },
    preview: entry => dialogs.preview(context(), entry),
    removeHistory: () => dialogs.confirm(context(), t('Clear clipboard history?', '清除剪贴板历史？'),
      t('All history entries saved on this device will be removed.', '将删除本机保存的全部历史条目。'),
      t('Clear history', '清除历史'), async () => {
        await ipc.invoke('clear_history');
        await refreshResource(true);
      }),
    toggle: () => { if (snapshot) void run('set_paused', { paused: !snapshot.paused }); },
    changeFolder: () => dialogs.folder(context()),
    openFolder: () => run('open_sync_folder'),
    refresh,
  };
}

function render() {
  renderShell();
  const ctx = context();
  const back = secondary.includes(current) && button(t('Back', '返回'), () => go(previous), { symbol: 'back', kind: 'plain back' });
  const needsStatus = ['overview', 'devices', 'files'].includes(current);
  const blocking = !ctx.s && needsStatus;
  const error = !blocking && lastError && notice(t('The app service is unavailable. Reconnecting…', '应用服务暂不可用，正在尝试重新连接…'), 'error');
  const waiting = !blocking && !snapshot && !lastError && notice(t('Loading settings and connection status…', '正在读取设置和连接状态…'), 'info');
  const loadingPage = blocking && [heading(
    ({ overview: t('Overview', '概览'), devices: t('Devices', '设备'), files: t('Files', '文件同步') })[current]),
    empty(lastError ? 'warning' : 'sync', lastError ? t('Connection status unavailable', '无法读取连接状态') : t('Getting device status', '正在读取设备状态'),
      lastError ? t('MacWinSync will retry automatically.', 'MacWinSync 会自动重试。') : t('Checking the local sync service.', '正在检查本机同步服务。'),
      lastError && button(t('Retry', '重试'), refresh, { symbol: 'refresh' }))];
  const content = h('div', { class: 'page', 'data-page': current }, back, error, waiting,
    ctx.s?.oversized_image_ms > dismissedImage && h('div', { role: 'status' },
      notice(t('A PNG exceeded 2 MiB and stayed on this computer. Use the sync folder for the original.',
        '有一张 PNG 超过 2 MiB，图片仅保留在本机。可通过同步目录传送原图。')),
      button(t('Dismiss', '知道了'), ctx.dismissImage, { kind: 'plain' })),
    settingsBusy && notice(t('Saving settings…', '正在保存设置…'), 'info'), loadingPage || pages[current](ctx));
  const next = content.outerHTML;
  if (signature === next) return;
  signature = next;

  // Keep the search cursor, settings draft, and opened log details during polls.
  const old = main.firstElementChild;
  const samePage = old?.dataset.page === current;
  const focused = document.activeElement;
  const focusKey = samePage && main.contains(focused) ? focused.dataset.focus : null;
  if (samePage) {
    const draft = old.querySelector('input[name="hours"]');
    const replacement = content.querySelector('input[name="hours"]');
    if (draft && replacement && !replacement.disabled && draft.value !== draft.defaultValue &&
        draft.defaultValue === replacement.defaultValue) replacement.value = draft.value;
    const expanded = new Set([...old.querySelectorAll('details[open]')].map(item => item.dataset.details));
    content.querySelectorAll('details').forEach(item => { item.open = expanded.has(item.dataset.details); });
  }
  const range = focusKey && focused instanceof HTMLInputElement && focused.type === 'search'
    ? [focused.selectionStart, focused.selectionEnd] : null;
  main.replaceChildren(content);
  thumbnails(current === 'clipboard' ? content : null, resources.clipboard.data);
  if (focusKey) {
    const restored = content.querySelector('[data-focus="' + CSS.escape(focusKey) + '"]:not(:disabled)');
    if (restored && !dialogs.active) {
      restored.focus({ preventScroll: true });
      if (range) restored.setSelectionRange(...range);
    }
  }
}

async function refreshResource(force = false) {
  const page = current;
  const resource = resources[page];
  if (!resource) return;
  const cadence = page === 'files' ? 4000 : 1500;
  if (!force && (resource.inFlight || Date.now() - (resource.lastRead ?? 0) < cadence)) return;
  const token = {};
  resource.inFlight = token;
  let changed = false;
  try {
    const data = await ipc.invoke(resourceCommands[page]);
    if (resource.inFlight !== token) return;
    const key = JSON.stringify(data);
    changed = resource.error || key !== resource.key;
    resource.key = key;
    resource.data = data;
    resource.error = false;
  } catch {
    if (resource.inFlight !== token) return;
    changed = !resource.error;
    resource.error = true;
    resource.key = undefined;
    resource.data = undefined;
  } finally {
    if (resource.inFlight === token) {
      resource.inFlight = null;
      resource.lastRead = Date.now();
    }
    if (changed && page === current) render();
  }
}

function refresh() {
  if (polling) return polling;
  const atRevision = revision;
  polling = (async () => {
    let changed = false;
    try {
      const response = await ipc.invoke('get_status');
      if (atRevision !== revision) return;
      const key = JSON.stringify(response);
      changed = Boolean(lastError) || key !== lastSnapshotKey;
      lastSnapshotKey = key;
      if (snapshot?.sync_folder !== response.sync_folder) {
        const folder = resources.files;
        folder.data = undefined;
        folder.key = undefined;
        folder.inFlight = null;
        folder.lastRead = 0;
      }
      if (snapshot?.paired.length === 0 && response.paired.length) offerCopyTest = true;
      if (!response.paired.length) offerCopyTest = false;
      snapshot = response;
      lastError = undefined;
      if (wantTrayCode && !dialogs.active) {
        wantTrayCode = false;
        dialogs.pair(context(), 'show');
      }
    } catch (error) {
      if (atRevision === revision) {
        changed = !lastError;
        lastError = error;
      }
    } finally {
      polling = null;
      if (changed) render();
    }
  })();
  return polling;
}

async function run(command, args = {}, feedback) {
  if (busy) return;
  const isSetting = command.startsWith('set_');
  const refocus = document.activeElement?.dataset.focus;
  const originPage = current;
  busy = true;
  settingsBusy = isSetting;
  render();
  try {
    await ipc.invoke(command, args);
    if (feedback) showMessage(feedback);
  } catch (error) {
    const label = isSetting ? t('Could not save settings. ', '无法保存设置。')
      : command === 'open_sync_folder' ? t('Could not open the sync folder. ', '无法打开同步目录。')
      : t('Action failed. ', '操作失败。');
    showMessage(label + String(error), true);
  } finally {
    revision++;
    if (polling) await polling;
    await refresh();
    if (['clear_logs', 'apply_history', 'set_history_retention_hours'].includes(command)) await refreshResource(true);
    busy = false;
    settingsBusy = false;
    render();
    if (originPage === current && refocus && document.activeElement === document.body) {
      main.querySelector('[data-focus="' + CSS.escape(refocus) + '"]:not(:disabled)')?.focus({ preventScroll: true });
    }
  }
}

systemTheme.addEventListener('change', () => applyPreferences(systemTheme));
document.addEventListener('keydown', event => {
  if (dialogs.active || event.isComposing || event.altKey) return;
  const command = snapshot?.platform === 'macos' ? event.metaKey : event.ctrlKey;
  if (command && !lastError && snapshot && !event.repeat) {
    if (event.shiftKey && event.key.toLowerCase() === 'p') {
      event.preventDefault();
      dialogs.pathPreview(context());
      return;
    }
    if (!event.shiftKey && event.key.toLowerCase() === 'k') {
      event.preventDefault();
      dialogs.panel(context());
      return;
    }
  }
  if (event.shiftKey) {
    if (command && current === 'files' && !lastError && event.key.toLowerCase() === 's' && canSend(snapshot)) {
      event.preventDefault();
      if (!event.repeat) void run('send_handoff', { retry: false });
    }
    return;
  }
  if (command && event.key.toLowerCase() === 'f' && ['clipboard', 'logs'].includes(current)) {
    event.preventDefault();
    main.querySelector('input[type="search"]')?.focus();
  }
});
void ipc.listen('macwinsync:pairing-code', () => {
  wantTrayCode = true;
  void refresh();
}).catch(error => showMessage(t('Could not connect to tray actions. ', '无法连接系统托盘操作。') + String(error), true));

render();
async function poll() {
  await refresh();
  void refreshResource();
  const live = !lastError && ['overview', 'files'].includes(current) && transferring(snapshot);
  setTimeout(poll, document.hidden ? 3500 : live ? 250 : 1000);
}
void poll();
