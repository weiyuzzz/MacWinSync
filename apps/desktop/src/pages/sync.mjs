import { transferProgress } from './progress.mjs';
import { handoff } from './handoff.mjs';
import { peerStatus } from '../status.mjs';
import { button, empty, group, h, notice, row, status } from '../ui/dom.mjs';
import { icon } from '../ui/icons.mjs';

export function statusLabel(t, state) {
  const labels = {
    ready: t('Sync ready', '同步就绪'), syncing: t('Syncing', '正在同步'),
    paused: t('Sync paused', '同步已暂停'), reconnecting: t('Reconnecting', '正在重新连接'),
    unpaired: t('Setup required', '等待配对'), reachable: t('Reachable', '可访问'),
    online: t('Online', '在线'), offline: t('Offline', '离线'), unknown: t('Status unknown', '状态未知'),
  };
  return labels[state];
}

function deviceIcon(platform) {
  return platform === 'macos' ? 'laptop' : 'screen';
}

function endpoint(ctx, peer) {
  const { t, s } = ctx;
  const key = peerStatus(peer, s.reconnecting);
  return h('div', { class: 'endpoint', 'data-state': key }, icon(deviceIcon(peer.platform), 20),
    h('div', { class: 'row-body' }, h('span', { class: 'node-name ellipsis', title: peer.name }, peer.name),
      status(statusLabel(t, key), key)));
}

function firstRun(ctx) {
  const { t, s, heading, showCode, connect } = ctx;
  return [
    heading(t('Connect your computers', '连接两台电脑'),
      t('Open MacWinSync on both computers on the same network.', '让两台电脑连接同一局域网，并分别打开 MacWinSync。')),
    group(t('1. Show a code on one computer', '1. 在一台电脑上显示配对码'),
      row(s.device_name, t('No paired devices', '尚无配对设备'),
        button(t('Show a pairing code', '显示配对码'), showCode, { kind: 'primary' }), deviceIcon(s.platform))),
    group(t('2. On the other computer, select the device showing the code', '2. 在另一台电脑上，选择显示配对码的设备'),
      (s.discovered ?? []).map(peer => row(peer.name, t('Nearby device', '附近设备'),
        button(t('Connect', '连接'), () => connect(peer), { key: 'discover:' + peer.id }), 'screen')),
      row(s.discovery_available === false ? t('Discovery unavailable', '设备发现不可用')
        : s.discovered?.length ? t('Can’t see your computer?', '找不到电脑？')
          : t('Looking for nearby computers…', '正在查找附近的电脑…'),
        t('Enter its IP address and six-digit code.', '输入对方的 IP 地址和六位配对码。'),
        button(t('Enter IP manually', '手动输入 IP'), () => connect(), { kind: 'plain' }))),
    notice(t('Pair only your own trusted devices. Clipboard content and folder deletions can sync automatically.',
      '请仅配对信任的设备。剪贴板内容和同步目录中的删除操作会自动同步。'), 'info'),
    button(t('Sync settings', '同步设置'), () => ctx.go('settings'), { kind: 'plain' }),
  ];
}

export function overview(ctx) {
  const { t, s, state, heading, add, openFolder, toggle, go, when } = ctx;
  if (!s.paired.length) return firstRun(ctx);
  const online = s.paired.filter(peer => peer.connected).length;
  const description = {
    ready: t('Your connected devices are ready to sync.', '已连接的设备可以开始同步。'),
    syncing: t('Transferring data or waiting for delivery.', '正在传输数据或等待送达。'),
    paused: s.paused ? t('Resume to restore your channel settings.', '恢复同步后将沿用各通道的原有设置。')
      : t('Both channels are off. Turn them on in Settings.', '两个通道均已关闭，可在设置中开启。'),
    unpaired: t('Pair another device to start sharing clipboard content and files.', '配对另一台设备，即可分享剪贴板和文件。'),
    offline: t('Your paired devices are offline.', '已配对设备当前离线。'),
    reachable: t('A paired device responds to network checks.', '已配对设备可以回应网络检查。'),
    reconnecting: t('Restoring connections after a network change or wake.', '正在恢复网络变化或唤醒后的连接。'),
    unknown: t('Waiting for a verified connection status.', '正在等待可验证的连接状态。'),
  };
  const addButton = button(t('Add device', '添加设备'), add, { symbol: 'plus', kind: 'primary' });
  const canLink = online > 0 && state !== 'paused' && !s.reconnecting;
  const channelState = canLink ? t('Connection available', '连接可用') : statusLabel(t, state);
  return [
    heading(t('Overview', '概览'), description[state], addButton),
    transferProgress(ctx),
    ctx.offerCopyTest && group(t('3. Test your first paste', '3. 测试第一次粘贴'),
      row(t('Copy a sample, then paste it into a text editor on the other computer.', '复制示例，然后在另一台电脑的文本编辑器中粘贴。'),
        t('This replaces your clipboard. Check the text on the other screen.', '示例将覆盖当前剪贴板，请在另一台电脑上核对文字。'),
        button(t('Copy sample', '复制示例'), () => ctx.copy('MacWinSync · ' + s.device_name + ' · ' + Date.now()),
          { kind: 'primary', disabled: !canLink || s.clipboard_paused })),
      button(t('Dismiss test', '结束测试'), ctx.finishTest, { kind: 'plain' })),
    h('section', { class: 'topology', 'aria-label': t('Device links', '设备连接') },
      h('div', { class: 'topology-head' }, h('h2', {}, t('Device links', '设备连接')), status(statusLabel(t, state), state)),
      h('div', { class: 'network' },
        h('div', { class: 'local-node' },
          h('div', { class: 'device-symbol' }, icon(deviceIcon(s.platform), 30)),
          h('strong', { class: 'node-name ellipsis', title: s.device_name }, s.device_name), h('small', {}, t('This device', '本机'))),
        h('div', { class: 'link-rail', 'data-linked': String(canLink), 'aria-hidden': 'true' }, h('span', {}, icon('sync', 20))),
        h('div', { class: 'endpoints' }, s.paired.map(peer => endpoint(ctx, peer))))),
    h('div', { class: 'actions overview-actions' },
      !s.paused && s.clipboard_paused && s.files_paused
        ? button(t('Sync settings', '同步设置'), () => go('settings'))
        : button(s.paused ? t('Resume sync', '恢复同步') : t('Pause sync', '暂停同步'), toggle,
          { symbol: s.paused ? 'play' : 'pause', disabled: ctx.busy }),
      button(t('Handoff panel', '接力面板'), ctx.panel, { symbol: 'search' }),
      button(t('Open sync folder', '打开同步文件夹'), openFolder, { symbol: 'files', disabled: ctx.busy })),
    s.clipboard_dropped > 0 && notice(t('Some clipboard updates were dropped while a device was offline. Details are in Clipboard.',
      '设备离线时有部分剪贴板更新被丢弃，可在剪贴板页面查看。')),
    s.conflict_count > 0 && notice(t(
      `${s.conflict_count} file conflict(s) recorded this session. Conflict copies were kept.`,
      `本次运行记录了 ${s.conflict_count} 个文件冲突，冲突副本已保留。`)),
    group(t('Sync channels', '同步通道'), h('div', { class: 'sync-pair' },
      row(t('Clipboard', '剪贴板'), s.clipboard_paused ? statusLabel(t, 'paused') : channelState,
        button(t('Open clipboard', '打开剪贴板'), () => go('clipboard'), { symbol: 'arrow', compact: true, kind: 'plain' }), 'clipboard'),
      row(t('Files', '文件同步'), s.files_paused ? statusLabel(t, 'paused') : channelState,
        button(t('Open Files', '打开文件同步'), () => go('files'), { symbol: 'arrow', compact: true, kind: 'plain' }), 'files'))),
    s.last_sync_ms > 0 && group(t('Recent activity', '最近活动'),
      row(s.last_sync_kind === 'received' ? t('Clipboard received', '已接收剪贴板') : t('Clipboard sent', '已发送剪贴板'),
        when(s.last_sync_ms), null, 'activity')),
  ];
}

export function devices(ctx) {
  const { t, s, heading, add, detail, run, when, connect } = ctx;
  return [
    heading(t('Devices', '设备'), t('Manage devices that can sync with this computer.', '管理可与本机同步的设备。'),
      button(t('Add device', '添加设备'), add, { symbol: 'plus', kind: 'primary' })),
    group(t('This device', '本机'), row(s.device_name, platformName(t, s.platform),
      button(t('Details', '详情'), () => detail(), { symbol: 'arrow', kind: 'plain' }), deviceIcon(s.platform))),
    group(t('Paired devices', '已配对设备'),
      s.paired.map(peer => {
        const state = peerStatus(peer, s.reconnecting);
        return row(peer.name, peer.last_sync_ms ? when(peer.last_sync_ms) : t('No recorded sync', '暂无同步记录'),
          h('div', { class: 'actions' }, status(statusLabel(t, state), state),
            button(t('Details', '详情'), () => detail(peer), { symbol: 'arrow', kind: 'plain', key: 'peer:' + peer.id })), deviceIcon(peer.platform));
      }),
      !s.paired.length && empty('devices', t('No paired devices yet', '尚无配对设备'),
        t('Use a six-digit code to pair another device.', '使用六位配对码连接另一台设备。'))),
    group(t('Nearby devices', '附近设备'),
      (s.discovered ?? []).map(peer => row(peer.name, t('Discovered on the local network', '通过局域网发现'),
        button(t('Connect', '连接'), () => connect(peer), { key: 'discover:' + peer.id }), 'screen')),
      !s.discovered?.length && h('p', { class: 'section-note' }, s.discovery_available === false
        ? t('Network discovery is unavailable. You can pair using an IP address.', '设备发现不可用。可以使用 IP 地址配对。')
        : t('Listening for devices on your network… Pair by IP if a device does not appear.', '正在监听局域网设备。也可以通过 IP 地址配对。')),
      s.paired.length > 0 && button(t('Check connections', '检查连接'), () => run('refresh_peer_status'), { symbol: 'refresh', kind: 'plain', disabled: ctx.busy })),
  ];
}

export function platformName(t, platform) {
  return ({ macos: 'macOS', windows: 'Windows', linux: 'Linux' })[platform] ?? t('Operating system unknown', '操作系统未知');
}

export function files(ctx) {
  const { t, s, heading, openFolder, changeFolder, go, state } = ctx;
  const unknown = t('Unknown', '未知');
  const count = value => value == null ? unknown : Intl.NumberFormat().format(value);
  const issue = ({
    permission: t('MacWinSync cannot read this folder. Check its permissions or choose another folder.', 'MacWinSync 无法读取该目录。请检查权限或选择其他目录。'),
    missing: t('The sync folder is missing. Restore it or choose another folder.', '同步目录不存在。请恢复该目录或选择其他目录。'),
    unavailable: t('The sync folder could not be read. Check the drive or folder and try again.', '无法读取同步目录。请检查驱动器或目录后重试。'),
  })[ctx.folderHealth];
  return [
    heading(t('Files', '文件同步'), t('Send a copy once or keep a folder in sync.', '通过剪贴板发送独立副本，或持续同步目录。'),
      button(t('Open folder', '打开文件夹'), openFolder, { kind: 'primary', symbol: 'files', disabled: ctx.busy })),
    transferProgress(ctx),
    handoff(ctx),
    issue && notice(issue, 'error'),
    group(t('Sync folder', '同步目录'),
      row(t('Folder on this device', '本机同步目录'), h('span', { class: 'mono', title: s.sync_folder }, s.sync_folder),
        button(t('Change folder…', '更换目录…'), changeFolder, { disabled: ctx.busy }), 'files'),
      row(t('Local files indexed', '已索引的本机文件'), null, h('strong', {}, count(s.file_count)))),
    group(t('Folder transfers this session', '本次运行的目录传输'),
      row(t('Connection status', '连接状态'), null, status(statusLabel(t, s.files_paused ? 'paused' : state), s.files_paused ? 'paused' : state)),
      row(t('Files sent', '已发送文件'), t('This device finished sending the file data.', '本机已完成文件数据发送。'), h('strong', {}, count(s.files_sent))),
      row(t('Confirmed saved by peers', '对端已确认保存'), t('The receiving device acknowledged a successful save.', '接收设备已回执，确认文件保存成功。'), h('strong', {}, count(s.files_saved))),
      row(t('Pending transfers or failures', '等待中的传输或失败'), t('Individual file status is unknown. See diagnostics for recorded issues.', '逐文件状态未知。可在诊断中查看已记录的问题。'),
        button(t('Diagnostics', '诊断'), () => go('logs'), { kind: 'plain', symbol: 'arrow' }))),
    group(t('Conflicts', '文件冲突'),
      s.conflict_count > 0
        ? row(t(`${s.conflict_count} reported this session`, `本次运行报告 ${s.conflict_count} 个`),
          s.latest_conflict?.conflict_path ?? t('A conflict copy was kept.', '已保留冲突副本。'), null, 'warning')
        : h('p', { class: 'section-note' }, s.conflict_count === 0
          ? t('No conflicts reported this session.', '本次运行尚未报告冲突。') : unknown)),
  ];
}
