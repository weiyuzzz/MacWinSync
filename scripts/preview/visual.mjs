import assert from 'node:assert/strict';
import path from 'node:path';
import { mkdir, readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { installPreview } from './fixture.mjs';

const moduleUrl = process.env.PLAYWRIGHT_MODULE
  ? pathToFileURL(path.resolve(process.env.PLAYWRIGHT_MODULE)).href : 'playwright';
const { chromium, webkit } = await import(moduleUrl);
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
const engine = process.env.MACWINSYNC_ENGINE === 'webkit' ? webkit : chromium;
const browser = await engine.launch({ executablePath: process.env.MACWINSYNC_BROWSER, args: process.env.MACWINSYNC_SINGLE_PROCESS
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
  await heading('Overview');
};
const verifyLayout = async label => {
  const over = await page.locator('.main').evaluate(el => el.scrollWidth - el.clientWidth);
  const body = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  assert(over <= 1 && body <= 1, `overflow ${label}: ${over}/${body}`);
};
try {
  await page.addInitScript(installPreview);
  await setScenario('connected');
  await nav('Settings');
  await click('Check for updates');
  await text('No newer stable version available.');
  await page.getByRole('switch', { name: 'Check at startup' }).click();
  await page.reload();
  await hasCall('check_update');
  await nav('Settings');
  await click('About');
  await page.getByRole('switch', { name: 'Check at startup' }).click();
  await page.evaluate(() => {
    window.preview.status.version = '1.0.1';
    window.preview.update = '1.1.0';
    window.preview.installFailure = 'signature';
  });
  await click('Check for updates');
  await text('Current version 1.0.1');
  await text('Version 1.1.0 is available.');
  await screenshot('20-update-900');
  await click('Download and install');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  assert(!await page.evaluate(() => window.preview.calls.some(([cmd]) => cmd === 'install_update')));
  // WebKit does not focus clicked buttons with the default platform Tab setting.
  if (engine === webkit) {
    await click('Download and install');
    await page.getByRole('dialog').locator('button.primary').click();
  } else {
    await page.keyboard.press('Enter');
    await page.keyboard.press('Tab');
    await page.keyboard.press('Enter');
  }
  await hasCall('install_update', { version: '1.1.0' });
  await text('Signature verification failed. Nothing was installed.');
  await page.setViewportSize({ width: 390, height: 650 });
  await verifyLayout('update failure');
  await screenshot('21-update-error-390');
  await click('Retry');
  await page.setViewportSize({ width: 1200, height: 800 });
  await nav('Overview');
  await verifyLayout('update notification');
  await screenshot('22-update-overview-1200');
  await nav('Settings');
  await page.getByLabel('Appearance').selectOption('dark');
  await page.getByLabel('Language').selectOption('zh');
  await page.setViewportSize({ width: 600, height: 500 });
  await click('查看更新');
  await click('下载并安装');
  await verifyLayout('confirm update');
  await screenshot('23-update-confirm-600');
  await click('取消');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await page.evaluate(() => localStorage.clear());
  assert.deepEqual(errors, [], 'Update flow browser exceptions');
  if (baseline) {
    await page.setViewportSize({ width: 480, height: 640 });
    await page.goto(url + 'baseline/');
    await page.waitForFunction(() => document.querySelector('#device_name')?.textContent === 'MacBook Pro');
    await screenshot('00-before-status', { fullPage: true });
  }
  await page.setViewportSize({ width: 900, height: 620 });
  await page.goto(url);
  await text('Sync ready');
  await screenshot('01-overview-light-900');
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
  assert.equal(await page.getByLabel('Nearby device').inputValue(), 'peer:workstation');
  await present(page.locator('input[name=ip]'), false);
  assert(await page.getByLabel('Six-digit code').evaluate(el => el === document.activeElement));
  await page.getByLabel('Nearby device').selectOption('manual');
  await page.locator('input[name=ip]').fill('::1');
  await page.getByLabel('Six-digit code').fill('111-111');
  await page.keyboard.press('Enter');
  await hasCall('request_pairing', { ip: '::1', code: '111111' });
  await page.getByText(/Pairing was declined/).waitFor();
  await page.getByLabel('Nearby device').selectOption('peer:workstation');
  await page.getByLabel('Six-digit code').fill('111111');
  await click('Pair device');
  await page.getByText(/Pairing was declined/).waitFor();
  await page.evaluate(() => window.preview.fail('request_pairing', 'connection timed out'));
  await click('Pair device');
  await page.getByText(/Connection timed out/).waitFor();
  await page.getByLabel('Six-digit code').fill('042 691');
  await page.getByLabel('Six-digit code').press('Enter');
  await text('Device paired.');
  await hasCall('request_pairing', { ip: '192.168.1.64', code: '042691' });
  await click('Set up input…');
  await heading('Layout and permissions');
  assert.equal(await page.getByLabel('Paired device').inputValue(), 'workstation');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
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
  for (const label of ['设备', '文件同步', '剪贴板', '设置']) { await nav(label); await verifyLayout(label); }
  await page.getByLabel('语言').selectOption('en');
  await heading('Settings');
  await page.getByLabel('Appearance').selectOption('light');

  await page.setViewportSize({ width: 1200, height: 800 });
  await setScenario('first-run');
  await text('No paired devices');
  await screenshot('11-first-run-light-1200');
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
  await setScenario('first-run');
  await click('Add device');
  await page.getByLabel('Six-digit code').fill('123456');
  await page.evaluate(() => { window.preview.status.discovered = [{ id: 'new', name: 'Another device', addresses: ['192.168.1.74'] }]; });
  await page.getByText(/Device changed/).waitFor();
  assert.equal(await page.getByLabel('Six-digit code').inputValue(), '');
  assert.equal(await page.getByLabel('Nearby device').inputValue(), '');
  await click('Show a pairing code');
  await text('042 691');
  await click('Enter code');
  await hasCall('cancel_pairing');
  await click('Show a pairing code');
  await text('042 691');
  await page.evaluate(() => {
    window.preview.status.paired.push({ id: 'new', name: 'Another device', fingerprint: 'bb'.repeat(32) });
    window.preview.expire();
  });
  await text('Device paired.');
  await click('Set up input…');
  await heading('Layout and permissions');
  assert.equal(await page.getByLabel('Paired device').inputValue(), 'new');
  await page.keyboard.press('Escape');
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
  await setScenario('windows');
  await nav('Devices');
  await click('Share input…');
  await page.getByLabel('Other screen position').selectOption('1');
  await verifyLayout('Windows input');
  await screenshot('15-input-windows-390');
  await click('Start control');
  await hasCall('start_input', { id: 'studio-mac', macLeft: true });
  await click('Stop sharing');
  await hasCall('stop_input');
  await click('Share input…');
  await click('Allow control');
  await click('Allow once');
  await hasCall('start_input', { id: 'studio-mac', control: false });
  await text('Waiting for the other device · 60 s to connect');
  await click('Stop sharing');
  await page.setViewportSize({ width: 900, height: 620 });
  await setScenario('connected');
  await nav('Devices');
  await click('Share input…');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await click('Share input…');
  await screenshot('16-input-mac-900');
  await click('Allow control');
  await page.evaluate(() => window.preview.fail('start_input', 'accessibility'));
  await click('Allow once');
  await page.getByText(/In System Settings/).waitFor();
  for (const [reason, message] of [
    ['mac_locked', 'Unlock this Mac'],
    ['mac_session_unavailable', 'Could not check whether this Mac is locked'],
    ['app_protection', 'System & App Protection Override'],
    ['device_control', 'Device Control & Data Access'],
  ]) {
    await page.evaluate(reason => window.preview.fail('start_input', reason), reason);
    await click('Allow once');
    await page.getByRole('dialog').getByText(message).waitFor();
    assert(await page.getByRole('button', { name: 'Allow once' }).isEnabled());
  }
  await screenshot('24-device-control-900');
  await page.setViewportSize({ width: 1200, height: 800 });
  await screenshot('25-device-control-1200');
  await page.setViewportSize({ width: 900, height: 620 });
  await page.getByLabel('Keyboard mapping').focus();
  await page.getByLabel('Keyboard mapping').selectOption('native');
  if (engine === webkit) await page.getByRole('button', { name: 'Allow once' }).focus();
  else {
    await page.keyboard.press('Tab');
    await page.keyboard.press('Tab');
  }
  await page.keyboard.press('Enter');
  await hasCall('start_input', { id: 'studio-win', swap: false });
  await text('Waiting for the other device · 60 s to connect');
  await click('Stop sharing');
  await setScenario('offline');
  await nav('Devices');
  assert(await page.getByRole('button', { name: 'Share input…' }).isDisabled());
  await setScenario('connected');
  await nav('Settings');
  await page.getByLabel('Appearance').selectOption('dark');
  await page.getByLabel('Language').selectOption('zh');
  await heading('设置');
  await page.setViewportSize({ width: 600, height: 500 });
  await nav('设备');
  await click('添加设备');
  await screenshot('29-pair-zh-600');
  await click('显示配对码');
  await text('042 691');
  await screenshot('30-show-code-zh-600');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog').waitFor({ state: 'hidden' });
  await click('共享键鼠…');
  await screenshot('31-share-input-zh-600');
  await click('允许对方控制');
  await page.evaluate(() => window.preview.fail('start_input', 'device_control'));
  await click('允许一次');
  await page.getByText(/设备控制和数据访问/).waitFor();
  await verifyLayout('device control');
  await screenshot('26-device-control-zh-600');
  await page.setViewportSize({ width: 390, height: 650 });
  await verifyLayout('device control narrow');
  await screenshot('27-device-control-zh-390');
  await page.setViewportSize({ width: 600, height: 500 });
  await click('允许一次');
  await text('等待对方在 60 秒内连接');
  await screenshot('17-input-dark-zh-600');
  await click('停止共享');
  await click('共享键鼠…');
  await page.getByLabel('对方屏幕位置').selectOption('2');
  await click('开始控制');
  await hasCall('start_input', { control: true, side: 2 });
  await click('停止共享');
  await page.evaluate(() => { window.preview.status.input = { id: 'studio-win', phase: 'recovering', outbound: true }; });
  await text('正在自动重连 · 最长 12 小时');
  await screenshot('28-recovering-zh-600');
  await click('停止共享');
  await click('配置…');
  await page.getByLabel('控制权限').selectOption('1');
  await page.getByLabel('允许与该设备互传文件').check();
  await page.getByLabel('共享复制的文件并允许粘贴').check();
  await screenshot('19-permissions-zh');
  await click('屏幕排列');
  await page.getByLabel('边缘停留').fill('150');
  const map = page.locator('.display-map');
  await map.scrollIntoViewIfNeeded();
  const rect = await map.boundingBox();
  await page.mouse.move(rect.x + rect.width*.81,rect.y+rect.height/2);
  await page.mouse.down();
  await page.mouse.move(rect.x + rect.width*.5,rect.y+rect.height*.18);
  await page.mouse.up();
  assert.equal(await map.getAttribute('data-side'), '2');
  await screenshot('18-layout-zh');
  await click('保存');
  await page.waitForFunction(()=>window.preview.calls.some(([c,a])=>c==='configure_sharing' && a.options.allow && a.options.side===2 && a.options.dwell===150 && a.options.clipboard_files));
  await click('显示或隐藏投放区');
  await hasCall('drop_target');
  await click('配置…');
  await click('撤销授权');
  await page.waitForFunction(()=>window.preview.calls.some(([c,a])=>c==='configure_sharing' && !a.options.id));
  assert.deepEqual(errors, [], 'Browser exceptions');
  console.log('Browser UI, IPC fixture, keyboard, failure and viewport checks passed');
} finally {
  await browser.close();
  server.close();
}
