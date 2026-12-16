import assert from 'node:assert/strict';
import path from 'node:path';
import { mkdir, readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { installPreview } from './fixture.mjs';

const moduleUrl = process.env.PLAYWRIGHT_MODULE
  ? pathToFileURL(path.resolve(process.env.PLAYWRIGHT_MODULE)).href : 'playwright';
const { chromium } = await import(moduleUrl);
const root = fileURLToPath(new URL('../../', import.meta.url));
const output = process.argv[2] ?? path.join(root, 'docs/ui/visual-tests');
const frontend = path.join(root, 'apps/desktop/src');
const config = JSON.parse(await readFile(path.join(root, 'apps/desktop/src-tauri/tauri.conf.json'), 'utf8'));
const baseline = process.env.MACWINSYNC_BASELINE_DIR && path.resolve(process.env.MACWINSYNC_BASELINE_DIR);
const mime = { '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.html': 'text/html', '.png': 'image/png' };
await mkdir(output, { recursive: true });
const server = createServer(async (req, res) => {
  const pathname = new URL(req.url, 'http://localhost').pathname;
  const old = pathname.startsWith('/baseline/');
  const directory = old ? baseline : frontend;
  if (!directory) { res.writeHead(404).end(); return; }
  const relative = pathname.slice(old ? '/baseline/'.length : 1);
  const file = path.join(directory, relative || 'index.html');
  if (!file.startsWith(directory + path.sep)) { res.writeHead(404).end(); return; }
  try {
    const body = await readFile(file);
    res.writeHead(200, {
      'Content-Type': mime[path.extname(file)] ?? 'application/octet-stream',
      'Content-Security-Policy': config.app.security.csp,
    }).end(body);
  } catch { res.writeHead(404).end(); }
});
const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH, args: process.env.MACWINSYNC_SINGLE_PROCESS
  ? ['--single-process', '--no-zygote', '--disable-gpu'] : [] });
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const url = 'http://127.0.0.1:' + server.address().port + '/';
const errors = [];
const context = await browser.newContext({ viewport: { width: 900, height: 620 }, colorScheme: 'light', locale: 'en-US' });
const page = await context.newPage();
await page.addInitScript(() => {
  let clipboard;
  Object.defineProperty(navigator, 'clipboard', { value: {
    writeText: async text => { clipboard = text; },
    readText: async () => clipboard,
  } });
});
page.on('pageerror', error => errors.push(error.message));
const screenshot = async (name, opts) => page.screenshot({ path: path.join(output, name + '.png'), ...opts });
const heading = text => page.getByRole('heading', { name: text, exact: true }).waitFor();
const click = label => page.getByRole('button', { name: label, exact: true }).click();
const nav = label => page.getByRole('navigation').getByRole('button', { name: label, exact: true }).click();
const text = value => page.getByText(value, { exact: true }).first().waitFor();
const present = async (locator, check = true) => assert.equal(await locator.isVisible(), check);
const hasCall = (cmd, arg) => page.waitForFunction(([cmd, arg]) =>
  window.preview.calls.some(([name, args]) => name === cmd && Object.entries(arg).every(([key, value]) => args[key] === value)), [cmd, arg ?? {}]);
const setScenario = async scenario => {
  await page.goto(url + '?fixture=' + encodeURIComponent(scenario));
  await heading(scenario === 'first-run' ? 'Connect your computers' : 'Overview');
};
const verifyLayout = async label => {
  const over = await page.locator('.main').evaluate(el => el.scrollWidth - el.clientWidth);
  const body = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  assert(over <= 1 && body <= 1, `overflow ${label}: ${over}/${body}`);
};
try {
  await page.addInitScript(installPreview);
  if (baseline) {
    await page.setViewportSize({ width: 480, height: 640 });
    await page.goto(url + 'baseline/');
    await page.waitForFunction(() => document.querySelector('#device_name')?.textContent === 'MacBook Pro');
    await screenshot('00-before-status', { fullPage: true });
    await page.setViewportSize({ width: 900, height: 620 });
  }
  await page.goto(url);
  await text('Sync ready');
  await screenshot('01-overview-light-900');
  await nav('Files');
  await page.getByLabel('Handoff device').selectOption('studio-win');
  await page.getByRole('switch', { name: 'Send copied files automatically' }).click();
  await hasCall('configure_handoff', { peer: 'studio-win', automatic: true });
  await page.keyboard.press('Meta+Shift+s');
  await text('25%');
  await text('50%');
  assert.equal(await page.getByRole('progressbar', { name: 'Walkthrough.mp4' }).evaluate(el => el.position), 0.25);
  await screenshot('16-handoff-900');
  await page.setViewportSize({ width: 600, height: 500 });
  await verifyLayout('handoff progress');
  await page.setViewportSize({ width: 900, height: 620 });
  await click('Cancel transfer');
  await click('Retry batch');
  await hasCall('send_handoff', { retry: true });
  await page.evaluate(() => { window.preview.status.handoff.phase = 'sent'; window.preview.status.handoff.done = 12 * 1048576; });
  await text('Sent · awaiting save confirmation');
  await page.evaluate(() => { window.preview.status.handoff.phase = 'saved'; });
  await text('Saved in the other computer’s inbox');
  await page.evaluate(() => {
    const s = window.preview.status;
    Object.assign(s.handoff, { phase: '', items: [], incoming_active: true,
      incoming: [{ name: 'Preview.png', size: 8388608 }], incoming_done: 5242880 });
    s.folder_progress = [{ path: 'Projects/Render.mov', peer: 'studio-win', receiving: false, done: 1048576, total: 4194304 }];
  });
  await text('Receiving from Studio PC');
  await text('Sending to Studio PC · Projects/Render.mov');
  await nav('Overview');
  await text('Receiving from Studio PC');
  await text('Syncing');
  await screenshot('17-incoming-900');
  await page.evaluate(() => { window.preview.status.handoff.incoming_active = false; window.preview.status.folder_progress = []; });
  await nav('Files');
  await click('Open Inbox');
  await hasCall('open_inbox');
  await page.getByLabel('Handoff device').selectOption('');
  await nav('Overview');
  await page.evaluate(() => window.preview.emit('macwinsync:pairing-code'));
  await text('Pairing code is inactive');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await click('Open sync folder');
  await hasCall('open_sync_folder');
  await click('Pause sync');
  await text('Sync paused');
  await click('Resume sync');
  await text('Sync ready');
  await click('Add device');
  await screenshot('03-add-device-light-900');
  await click('Show a pairing code');
  await text('042 691');
  await page.getByRole('progressbar').waitFor();
  await screenshot('04-pairing-code-light-900');
  await page.keyboard.press('Escape');
  await hasCall('cancel_pairing');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await click('Add device');
  await click('Connect to another device');
  await page.getByLabel('Nearby device').selectOption('workstation');
  await page.getByLabel('Six-digit code').fill('111111');
  await click('Pair device');
  await page.getByText(/Pairing was declined/).waitFor();
  await page.evaluate(() => window.preview.fail('request_pairing', 'connection timed out'));
  await click('Pair device');
  await page.getByText(/Connection timed out/).waitFor();
  await page.getByLabel('Six-digit code').fill('042 691');
  await page.getByLabel('Six-digit code').press('Enter');
  await text('Device paired.');
  await click('Done');
  await heading('Devices');
  await screenshot('02-devices-light-900');
  await click('Check connections');
  await hasCall('refresh_peer_status');
  await page.getByRole('button', { name: 'Details' }).nth(1).click();
  await page.getByRole('heading', { name: 'Studio PC' }).waitFor();
  await click('Remove device…');
  await heading('Remove this device?');
  await click('Cancel');
  assert.equal(await page.evaluate(() => window.preview.calls.filter(([name]) => name === 'remove_peer').length), 0);
  await page.getByRole('button', { name: 'Details' }).nth(1).click();
  await click('Remove device…');
  await click('Remove device');
  await hasCall('remove_peer', { id: 'studio-win' });

  await nav('Files');
  await screenshot('05-files-light-900');
  await click('Change folder…');
  await page.getByLabel('Absolute folder path').fill('C:\\Users\\Alex\\MacWinSync');
  await click('Use this folder');
  await hasCall('set_sync_folder', { path: 'C:\\Users\\Alex\\MacWinSync' });
  await text('C:\\Users\\Alex\\MacWinSync');
  await click('Change folder…');
  await click('Browse…');
  await hasCall('pick_sync_folder');
  await text('/Users/alex/Shared');
  await page.evaluate(() => window.preview.fail('open_sync_folder', 'Permission denied'));
  await click('Open folder');
  await page.getByText(/Permission denied/).waitFor();

  await nav('Clipboard');
  await text('Release checklist — verify both installers');
  await page.locator('.thumbnail-ready').waitFor();
  await screenshot('06-clipboard-light-900');
  await page.keyboard.press('Meta+f');
  assert.equal(await page.evaluate(() => document.activeElement.type), 'search');
  await page.keyboard.type('checklist');
  await present(page.getByText('https://github.com/weiyuzzz/MacWinSync', { exact: true }), false);
  await click('Copy');
  await hasCall('apply_history', { id: 'text-1' });
  await page.getByRole('searchbox').fill('');
  await click('Preview');
  await page.locator('canvas.image-preview').waitFor();
  await page.keyboard.press('Escape');
  await click('Clear history…');
  await click('Clear history');
  await text('No clipboard history');
  await click('Privacy settings');
  const paused = page.getByRole('switch', { name: 'Pause history recording' });
  await paused.click();
  await page.waitForFunction(() => document.querySelector('[aria-label="Pause history recording"]').getAttribute('aria-checked') === 'true');
  await screenshot('08-privacy-light-900');
  await page.evaluate(() => window.preview.fail('set_history_filter_secrets', 'Write failed'));
  await page.getByRole('switch', { name: 'Filter sensitive history entries' }).click();
  await page.getByText(/Write failed/).waitFor();
  assert.equal(await page.getByRole('switch', { name: 'Filter sensitive history entries' }).getAttribute('aria-checked'), 'true');
  await page.getByRole('spinbutton').fill('24');
  await click('Save');
  await hasCall('set_history_retention_hours', { hours: 24 });
  await nav('Settings');
  await screenshot('07-settings-light-900');
  const autostart = page.getByRole('switch', { name: 'Start at login' });
  await autostart.click();
  await hasCall('set_auto_start', { enabled: false });
  await click('About');
  await heading('About MacWinSync');
  await click('GitHub');
  await hasCall('open_project_site');
  await nav('Settings');
  await click('Diagnostics');
  await text('A device was paired.');
  await screenshot('09-diagnostics-light-900');
  await click('Open log file');
  await hasCall('open_log_contents');
  await page.getByLabel('Log level').selectOption('warn');
  await text('A paired device did not respond to a connection check.');
  await click('Copy results');
  assert.match(await page.evaluate(() => navigator.clipboard.readText()), /probe Travel laptop: offline/);
  await click('Clear view');
  await text('No events to show');

  await page.setViewportSize({ width: 600, height: 500 });
  await nav('Settings');
  await page.getByLabel('Appearance').selectOption('dark');
  await page.getByLabel('Language').selectOption('zh');
  await heading('设置');
  await nav('概览');
  await verifyLayout('Chinese overview');
  await screenshot('10-overview-dark-zh-600');
  await page.evaluate(() => { window.preview.status.folder_progress = [
    { path: '设计/演示视频.mp4', peer: 'workstation', receiving: true, done: 6 * 1048576, total: 8 * 1048576 }
  ]; });
  await text('75%');
  await verifyLayout('Chinese progress');
  await screenshot('18-progress-dark-zh-600');
  await page.evaluate(() => { window.preview.status.folder_progress = []; });
  for (const label of ['设备', '文件同步', '剪贴板', '设置']) { await nav(label); await verifyLayout(label); }
  await page.getByLabel('语言').selectOption('en');
  await heading('Settings');
  await page.getByLabel('Appearance').selectOption('light');

  await page.setViewportSize({ width: 1200, height: 800 });
  await setScenario('first-run');
  await text('No paired devices');
  await screenshot('11-first-run-light-1200');
  await page.setViewportSize({ width: 600, height: 500 });
  await verifyLayout('first run');
  await page.keyboard.press('Tab');
  await click('Show a pairing code');
  await text('042 691');
  await page.keyboard.press('Escape');
  await hasCall('cancel_pairing');
  await click('Enter IP manually');
  assert.equal(await page.getByRole('textbox', { name: 'IP address', exact: true }).inputValue(), '');
  await page.keyboard.press('Escape');
  await click('Connect');
  assert.equal(await page.getByRole('textbox', { name: 'IP address', exact: true }).inputValue(), '192.168.1.64');
  await page.getByLabel('Six-digit code').fill('042691');
  await click('Pair device');
  await click('Done');
  await verifyLayout('first copy');
  await screenshot('15-first-copy-600');
  await click('Copy sample');
  assert.match(await page.evaluate(() => navigator.clipboard.readText()), /^MacWinSync · /);
  await click('Dismiss test');
  await nav('Settings');
  await page.getByRole('switch', { name: 'Clipboard sync' }).click();
  await hasCall('set_channel_paused', { channel: 'clipboard', paused: true });
  await click('Pause sync');
  await click('Resume sync');
  assert.equal(await page.getByRole('switch', { name: 'Clipboard sync' }).isChecked(), false);
  assert.equal(await page.getByRole('switch', { name: 'File sync' }).isChecked(), true);
  await page.getByRole('switch', { name: 'File sync' }).click();
  await hasCall('set_channel_paused', { channel: 'files', paused: true });
  await nav('Overview');
  await text('Both channels are off. Turn them on in Settings.');
  await setScenario('oversized');
  await click('Dismiss');
  await present(page.getByText(/A PNG exceeded/), false);
  await page.setViewportSize({ width: 600, height: 500 });
  await setScenario('offline');
  await text('Your paired devices are offline.');
  await screenshot('12-offline-light-600');
  await setScenario('reconnecting');
  await text('Restoring connections after a network change or wake.');
  await setScenario('transferring');
  await text('Syncing');
  await page.setViewportSize({ width: 390, height: 650 });
  for (const label of ['Overview', 'Devices', 'Files', 'Clipboard', 'Settings']) { await nav(label); await verifyLayout(label); }
  await screenshot('13-settings-compact-390');
  await setScenario('windows');
  await nav('Clipboard');
  await page.keyboard.press('Control+f');
  assert.equal(await page.evaluate(() => document.activeElement.type), 'search');
  await nav('Overview');
  await page.evaluate(() => { HTMLDialogElement.prototype.showModal = undefined; });
  await click('Add device');
  await page.locator('.legacy-modal').waitFor();
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await setScenario('unavailable');
  await text('Connection status unavailable');
  await screenshot('14-backend-unavailable-390');
  assert.deepEqual(errors, [], 'Browser exceptions');
  console.log('Browser UI, IPC fixture, keyboard, failure and viewport checks passed');
} finally {
  await browser.close();
  server.close();
}
