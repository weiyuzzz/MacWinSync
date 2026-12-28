import { button, group, h, notice, row } from '../ui/dom.mjs';

function select(label, selected, options, set) {
  return h('select', { 'aria-label': label, 'data-focus': label, onchange: event => set(event.target.value) },
    options.map(([value, name]) => h('option', { value, selected: value === selected }, name)));
}

function settingSwitch(ctx, name, value, command, arg = 'enabled') {
  return h('button', { type: 'button', class: 'switch', role: 'switch', 'aria-label': name,
    'aria-checked': String(value === true), 'data-focus': command, disabled: ctx.busy || typeof value !== 'boolean',
    onclick: () => ctx.run(command, { [arg]: !value }) });
}

export function settings(ctx) {
  const { t, s, heading, preferences, prefer, go, detail, toggle } = ctx;
  const link = (label, page) => button(label, () => go(page), { symbol: 'arrow', kind: 'plain' });
  const appearance = t('Appearance', '外观');
  const language = t('Language', '语言');
  const start = t('Start at login', '登录时启动');
  return [
    heading(t('Settings', '设置'), t('Customize how MacWinSync works on this device.', '配置 MacWinSync 在本机的运行方式。')),
    group(t('General', '通用'),
      row(start, t('Run MacWinSync when you sign in.', '登录系统后自动运行 MacWinSync。'), settingSwitch(ctx, start, s?.auto_start, 'set_auto_start')),
      row(appearance, null, select(appearance, preferences.theme,
        [['system', t('System', '跟随系统')], ['light', t('Light', '浅色')], ['dark', t('Dark', '深色')]], value => prefer('theme', value))),
      row(language, null, select(language, preferences.language,
        [['system', t('System', '跟随系统')], ['en', 'English'], ['zh', '简体中文']], value => prefer('language', value))),
      row(t('Software update', '软件更新'), s?.version && t(`Version ${s.version}`, `版本 ${s.version}`),
        ctx.updates?.state.version ? link(t('View update', '查看更新'), 'about') :
          button(t('Check for updates', '检查更新'), () => { go('about'); void ctx.updates.check(); },
            { disabled: !s || ctx.updates?.busy() }))),
    group(t('Sync', '同步'),
      row(t('Clipboard and file sync', '剪贴板与文件同步'), t('Pause or resume both sync channels.', '同时暂停或恢复两个同步通道。'),
        button(s?.paused ? t('Resume sync', '恢复同步') : t('Pause sync', '暂停同步'), toggle, { disabled: ctx.busy || !s })),
      row(t('Sync folder', '同步目录'), s?.sync_folder, link(t('Files', '文件同步'), 'files'))),
    group(t('Privacy & security', '隐私与安全'),
      row(t('Clipboard privacy', '剪贴板隐私'), t('History, offline recovery and data protection.', '管理历史记录、离线恢复及数据保护。'),
        link(t('Privacy settings', '隐私设置'), 'privacy'), 'shield')),
    group(t('Advanced', '高级'),
      row(t('Device identity', '设备身份'), t('View the device ID, addresses and certificate fingerprint.', '查看设备 ID、地址和证书指纹。'),
        button(t('Details', '详情'), () => detail(), { symbol: 'arrow', kind: 'plain', disabled: !s }), 'devices'),
      row(t('Diagnostics & logs', '诊断与日志'), t('Inspect network and application events.', '查看网络和应用事件。'),
        link(t('Diagnostics', '诊断'), 'logs'), 'logs')),
    group(t('About', '关于'),
      row('MacWinSync', s?.version ? t(`Version ${s.version}`, `版本 ${s.version}`) : null,
        link(t('About', '关于'), 'about'), 'info')),
  ];
}

export function privacy(ctx) {
  const { t, s, heading, run } = ctx;
  const paused = t('Pause history recording', '暂停历史记录');
  const filter = t('Filter sensitive history entries', '过滤敏感历史内容');
  const recovery = t('Offline clipboard recovery', '离线剪贴板恢复');
  const pending = t('Protect sensitive pending content', '保护待发送的敏感内容');
  const retention = t('Expire history after', '历史记录自动过期');
  const savedHours = s?.history_retention_hours;
  return [
    heading(t('Privacy & security', '隐私与安全'), t('Manage what MacWinSync saves on this device.', '管理 MacWinSync 在本机保存的内容。')),
    group(t('Clipboard history', '剪贴板历史'),
      row(paused, t('Stop saving new history entries on this device.', '停止在本机保存新历史条目。'),
        settingSwitch(ctx, paused, s?.history_paused, 'set_history_paused', 'paused')),
      row(filter, t('Skip text that looks like a password or token when recording history.', '记录历史时跳过疑似密码或令牌的文本。'),
        settingSwitch(ctx, filter, s?.history_filter_secrets, 'set_history_filter_secrets')),
      row(retention, t('Enter a number of hours. Use 0 to keep history until it is cleared or replaced.', '输入小时数。输入 0 可保留至手动清除或被新记录替换。'),
        h('form', { class: 'actions', onsubmit: event => {
          event.preventDefault();
          const hours = event.currentTarget.elements.hours.valueAsNumber;
          if (Number.isSafeInteger(hours) && hours >= 0) run('set_history_retention_hours', { hours });
        } }, h('input', { type: 'number', class: 'hours', min: 0, max: Number.MAX_SAFE_INTEGER, step: 1,
          name: 'hours', value: savedHours, required: true, disabled: ctx.busy || savedHours == null,
          'aria-label': retention, 'data-focus': 'hours' }),
        h('button', { class: 'button', type: 'submit', disabled: ctx.busy || savedHours == null }, t('Save', '保存'))))),
    s?.history_secret_dropped > 0 && notice(t(
      `The history filter skipped ${s.history_secret_dropped} suspected sensitive copies this session.`,
      `本次运行中，历史记录过滤器跳过了 ${s.history_secret_dropped} 条疑似敏感内容。`), 'info'),
    group(t('Offline clipboard recovery', '离线剪贴板恢复'),
      row(recovery, t('Save the latest unsent eligible copy locally so it can be retried after restart.', '在本机保存最近一条符合条件的未发送内容，重启后可重试。'),
        settingSwitch(ctx, recovery, s?.offline_clipboard_recovery, 'set_offline_clipboard_recovery')),
      row(pending, t('Skip saving new offline copies that look like passwords or tokens.', '离线队列会跳过新复制的疑似密码或令牌。'),
        settingSwitch(ctx, pending, s?.pending_filter_secrets, 'set_pending_filter_secrets'))),
    group(t('Live sync and encryption', '实时同步与加密'),
      row(t('Live clipboard sync', '实时剪贴板同步'),
        t('Live sync can still send clipboard content to paired devices while history is paused or either filter is enabled.', '即使暂停历史记录或启用了任一过滤开关，实时同步仍可能向配对设备发送剪贴板内容。'), null, 'sync'),
      row(t('Transfer and local storage', '传输与本机存储'),
        t('Paired devices use authenticated TLS 1.3. Clipboard history and eligible recovery data are encrypted on this device. The key uses operating system protection when available.',
          '配对设备使用经过身份验证的 TLS 1.3。剪贴板历史和符合条件的恢复数据会加密后保存在本机。系统支持时，密钥由操作系统保护。'), null, 'shield')),
  ];
}

function softwareUpdate(ctx) {
  const { t, updates, preferences, prefer, s } = ctx;
  const { phase, version, percent, error } = updates.state;
  const available = phase === 'available';
  const failure = {
    manifest: t('No valid update for this platform on GitHub. Try again later.', 'GitHub 暂无适用于本机的有效更新清单，请稍后重试。'),
    signature: t('Signature verification failed. Nothing was installed.', '更新签名校验失败，已停止安装。'),
    download: t('Download failed. Check your connection and try again.', '下载失败，请检查网络后重试。'),
    install: t('Installation failed. Check permissions and try again.', '安装未完成，请检查系统权限后重试。'),
  };
  const detail = {
    idle: t('Check GitHub for stable releases.', '从 GitHub 检查最新正式版。'),
    checking: t('Checking GitHub…', '正在检查 GitHub 发布版本…'),
    current: t('No newer stable version available.', '暂无更新的正式版。'),
    available: t(`Version ${version} is available.`, `发现新版本 ${version}。`),
    downloading: t('Downloading update…', '正在下载更新…') + (percent == null ? '' : ` ${percent}%`),
    installing: t('Installing and restarting…', '正在安装，即将重启…'),
    failed: failure[error] ?? t('Could not check for updates. Check your connection and retry.', '检查更新失败，请检查网络后重试。'),
  };
  const auto = preferences.checkOnStart === 'on';
  const label = t('Check at startup', '启动时检查更新');
  return group(t('Software update', '软件更新'),
    row(t(`Current version ${s?.version ?? '—'}`, `当前版本 ${s?.version ?? '—'}`),
      h('span', { role: 'status', class: phase === 'failed' ? 'update-error' : null }, detail[phase]),
      button(available ? t('Download and install', '下载并安装') :
        phase === 'failed' ? t('Retry', '重试') : t('Check for updates', '检查更新'),
        available ? ctx.confirmUpdate : updates.check,
        { kind: available ? 'primary' : '', disabled: !s || updates.busy(), key: 'update' })),
    row(label, t('Check GitHub for stable releases. Ask before downloading.', '从 GitHub 检查正式版，确认后才会下载。'),
      h('button', { type: 'button', class: 'switch', role: 'switch', 'aria-label': label,
        'aria-checked': String(auto), 'data-focus': 'checkOnStart',
        onclick: () => prefer('checkOnStart', auto ? 'off' : 'on') })));
}

export function about(ctx) {
  const { heading, t, s } = ctx;
  return [
    heading(t('About MacWinSync', '关于 MacWinSync'),
      t('Peer-to-peer clipboard and folder sync for macOS and Windows.', '适用于 macOS 和 Windows 的点对点剪贴板与文件夹同步工具。')),
    softwareUpdate(ctx),
    group(t('Application', '应用'),
      row(t('License', '许可证'), null, h('strong', {}, 'MIT')),
      row(t('Source code', '源代码'), 'weiyuzzz/MacWinSync',
        button('GitHub', () => ctx.run('open_project_site'), { symbol: 'external', disabled: ctx.busy || !s }))),
  ];
}
