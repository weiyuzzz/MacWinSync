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

export function overview(ctx) {
  const { t, s, state, heading, add, openFolder, toggle, go, when } = ctx;
  const online = s.paired.filter(peer => peer.connected).length;
  const description = {
    ready: t('Your connected devices are ready to sync.', '已连接的设备可以开始同步。'),
    syncing: t('Sync work is queued for connected devices.', '有同步任务等待发送至已连接设备。'),
    paused: t('Resume sync to exchange clipboard content and files.', '恢复同步后可继续分享剪贴板和文件。'),
    unpaired: t('Pair another device to start sharing clipboard content and files.', '配对另一台设备，即可分享剪贴板和文件。'),
    offline: t('Your paired devices are offline.', '已配对设备当前离线。'),
    reachable: t('A paired device responds to network checks.', '已配对设备可以回应网络检查。'),
    reconnecting: t('Restoring connections after a network change or wake.', '正在恢复网络变化或唤醒后的连接。'),
    unknown: t('Waiting for a verified connection status.', '正在等待可验证的连接状态。'),
  };
  const addButton = button(t('Add device', '添加设备'), add, { symbol: 'plus', kind: 'primary' });
  const canLink = online > 0 && !s.paused && !s.reconnecting;
  const channelState = canLink ? t('Connection available', '连接可用') : statusLabel(t, state);
  return [
    heading(t('Overview', '概览'), description[state],
      s.paired.length ? addButton : null),
    ctx.updates?.state.phase === 'available' && row(
      t(`MacWinSync ${ctx.updates.state.version} is available`, `发现新版本 ${ctx.updates.state.version}`), null,
      button(t('View update', '查看更新'), () => go('about'), { symbol: 'arrow', kind: 'plain' })),
    h('section', { class: 'topology', 'aria-label': t('Device links', '设备连接') },
      h('div', { class: 'topology-head' }, h('h2', {}, t('Device links', '设备连接')), status(statusLabel(t, state), state)),
      h('div', { class: 'network' },
        h('div', { class: 'local-node' },
          h('div', { class: 'device-symbol' }, icon(deviceIcon(s.platform), 30)),
          h('strong', { class: 'node-name ellipsis', title: s.device_name }, s.device_name), h('small', {}, t('This device', '本机'))),
        h('div', { class: 'link-rail', 'data-linked': String(canLink), 'aria-hidden': 'true' }, h('span', {}, icon('sync', 20))),
        h('div', { class: 'endpoints' }, s.paired.length
          ? s.paired.map(peer => endpoint(ctx, peer))
          : h('div', { class: 'endpoint' }, h('div', {}, h('div', { class: 'row-title' }, t('No paired devices', '尚无配对设备')), h('small', {}, t('Add your first device', '添加第一台设备'))))))),
    h('div', { class: 'actions overview-actions' },
      s.paired.length === 0 && addButton,
      button(s.paused ? t('Resume sync', '恢复同步') : t('Pause sync', '暂停同步'), toggle,
        { symbol: s.paused ? 'play' : 'pause', disabled: ctx.busy }),
      button(t('Open sync folder', '打开同步文件夹'), openFolder, { symbol: 'files', disabled: ctx.busy })),
    s.clipboard_dropped > 0 && notice(t('Some clipboard updates were dropped while a device was offline. Details are in Clipboard.',
      '设备离线时有部分剪贴板更新被丢弃，可在剪贴板页面查看。')),
    s.conflict_count > 0 && notice(t(
      `${s.conflict_count} file conflict(s) recorded this session. Conflict copies were kept.`,
      `本次运行记录了 ${s.conflict_count} 个文件冲突，冲突副本已保留。`)),
    group(t('Sync channels', '同步通道'), h('div', { class: 'sync-pair' },
      row(t('Clipboard', '剪贴板'), channelState,
        button(t('Open clipboard', '打开剪贴板'), () => go('clipboard'), { symbol: 'arrow', compact: true, kind: 'plain' }), 'clipboard'),
      row(t('Files', '文件同步'), channelState,
        button(t('Open Files', '打开文件同步'), () => go('files'), { symbol: 'arrow', compact: true, kind: 'plain' }), 'files'))),
    s.last_sync_ms > 0 && group(t('Recent activity', '最近活动'),
      row(s.last_sync_kind === 'received' ? t('Clipboard received', '已接收剪贴板') : t('Clipboard sent', '已发送剪贴板'),
        when(s.last_sync_ms), null, 'activity')),
  ];
}

function inputSharing(ctx) {
  const { s, t, run } = ctx;
  if (!s.paired.length || !['macos', 'windows'].includes(s.platform)) return null;
  const peer = s.paired.find(item => item.id === s.input?.id);
  const ready = !s.paused && !s.reconnecting && s.paired.some(item => item.connected);
  const hint = s.paused ? t('Resume sync to share input.', '恢复同步后可共享键鼠。')
    : s.reconnecting ? t('Restoring the device connection…', '正在恢复设备连接…')
    : !ready ? t('Connect a paired device first.', '请先连接已配对的设备。')
    : t('Start from either computer. An existing session reconnects after wake.', '任一端都能发起控制，已有会话在唤醒后自动重连。');
  const outbound = s.input?.outbound;
  const phases = {
    prompting: t('Confirm the request on this computer', '请在本机确认控制请求'),
    recovering: t('Reconnecting automatically · Up to 12 hours', '正在自动重连 · 最长 12 小时'),
    waiting: outbound ? t('Waiting for approval…', '等待对方确认…') : t('Waiting for the other device · 60 s to connect', '等待对方在 60 秒内连接'),
    ready: outbound ? t('Connected · Move to the shared edge', '已连接 · 移到共享边缘可跨屏')
      : t('Connected · Waiting for the other pointer', '已连接 · 等待对方鼠标移入'),
    active: outbound ? t('Sharing input · F12 to stop', '正在控制对方 · F12 结束')
      : t('This computer is being controlled', '对方正在控制本机'),
  };
  const saved = s.paired.find(item => item.id === s.sharing?.id && item.fingerprint === s.sharing.fingerprint);
  const details = saved && [saved.name, s.sharing.allow && t('Trusted controller','已允许控制本机'), s.sharing.connect && t('Connect at launch','启动时连接'), s.sharing.files && t('Files enabled','已开启文件传输')].filter(Boolean).join(' · ');
  const transfer = {
    sending: t('Sending…','正在发送…'), receiving: t('Receiving…','正在接收…'),
    copied: t('Ready to paste · Saved in Downloads/MacWinSync','可以粘贴 · 已存到下载/MacWinSync'),
    received: t('Saved in Downloads/MacWinSync','已存到下载/MacWinSync'),
    sent: t('The other device saved the files.','对端已保存文件。'),
    failed: t('Transfer failed. Check both devices and resend to resume.','传输失败。检查两端设置后重新发送以续传。'),
  };
  return group(t('Mouse and keyboard', '鼠标与键盘'),
    s.input ? row(peer?.name ?? s.input.id, phases[s.input.phase] ?? t('Checking session…', '正在检查会话…'),
      button(t('Stop sharing', '停止共享'), () => run('stop_input'), { key: 'stop-input' }))
      : row(t('Control either computer', '跨屏控制'), hint,
        button(t('Share input…', '共享键鼠…'), ctx.input, { key: 'setup-input', disabled: !ready || ctx.busy })),
    row(t('Layout and permissions','屏幕排列与权限'),details || t('Choose an edge, startup behavior and file access.','设置跨屏方向、自动连接和文件权限。'),
      button(t('Configure…','配置…'),ctx.sharing,{key:'sharing'})),
    saved && s.sharing.files && row(t('Drop files here','将文件拖到窗口内'), transfer[s.handoff] || t('Confirm before sending. Open a drop target at the shared edge.','发送前需确认。可在共享边缘显示投放区。'),
      ['sending','receiving'].includes(s.handoff) ? button(t('Cancel','取消'),()=>run('cancel_handoff')) :
      button(t('Toggle drop target','显示或隐藏投放区'),()=>run('drop_target'),{disabled:!ready})));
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
    inputSharing(ctx),
    group(t('Nearby devices', '附近设备'),
      (s.discovered ?? []).map(peer => row(peer.name, t('Discovered on the local network', '通过局域网发现'),
        button(t('Pair…', '配对…'), () => connect(peer), { key: 'discover:' + peer.id }), 'screen')),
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
    heading(t('Files', '文件同步'), t('Share changes in one folder with your paired devices.', '在已配对设备之间共享同步目录内的文件更改。'),
      button(t('Open folder', '打开文件夹'), openFolder, { kind: 'primary', symbol: 'files', disabled: ctx.busy })),
    issue && notice(issue, 'error'),
    group(t('Sync folder', '同步目录'),
      row(t('Folder on this device', '本机同步目录'), h('span', { class: 'mono', title: s.sync_folder }, s.sync_folder),
        button(t('Change folder…', '更换目录…'), changeFolder, { disabled: ctx.busy }), 'files'),
      row(t('Local files indexed', '已索引的本机文件'), null, h('strong', {}, count(s.file_count)))),
    group(t('Transfers this session', '本次运行的传输'),
      row(t('Connection status', '连接状态'), null, status(statusLabel(t, state), state)),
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
