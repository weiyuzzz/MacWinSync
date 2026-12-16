import { batchMeters } from './progress.mjs';
import { button, group, h, notice, row } from '../ui/dom.mjs';

export function canSend(s) {
  const x = s?.handoff;
  return Boolean(x?.peer && !s.paused && !s.clipboard_paused && !s.files_paused &&
    !['preparing', 'sending', 'sent'].includes(x.phase) &&
    s.paired.some(p => p.id === x.peer && p.handoff_capable && p.connected));
}

export function handoff({ s, t, busy, run }) {
  const x = s.handoff;
  if (!x) return null;
  const peerLabel = t('Handoff device', '接力设备');
  const autoLabel = t('Send copied files automatically', '自动发送复制的文件');
  const configure = (peer, automatic) => run('configure_handoff', { peer, automatic });
  const sending = ['preparing', 'sending'].includes(x.phase);
  const locked = busy || sending || x.phase === 'sent';
  const enabled = canSend(s) && !busy;
  const shortcut = s.platform === 'macos' ? '⌘⇧S' : 'Ctrl+Shift+S';
  const state = {
    preparing: t('Preparing files', '正在准备文件'), sending: t('Sending', '正在发送'),
    sent: t('Sent files', '已发送的文件'),
    saved: t('Saved in the other computer’s inbox', '已保存到对方收件箱'),
    failed: t('Transfer interrupted', '传输中断'), cancelled: t('Cancelled', '已取消'),
  }[x.phase];
  return group(t('Clipboard handoff', '剪贴板接力'),
    row(peerLabel, t('Select each other on both computers for this session. Received files stay in Inbox.',
      '本次运行中，请在两台电脑上互选对方。收到的文件会保留在收件箱。'),
    h('select', { class: 'handoff-peer', 'aria-label': peerLabel, 'data-focus': 'handoff-peer', disabled: locked,
      onchange: e => configure(e.target.value, false) },
    h('option', { value: '' }, t('Off', '关闭')),
    s.paired.map(peer => h('option', { value: peer.id, selected: peer.id === x.peer, disabled: !peer.handoff_capable || !peer.connected },
      peer.name + (!peer.connected ? t(' · Offline', ' · 离线') : !peer.handoff_capable ? t(' · Update required', ' · 需要升级') : ''))))),
    x.peer && row(autoLabel, t('Includes folders and PNGs over 2 MiB. Up to 32 MiB and 256 entries per batch.',
      '包括目录和超过 2 MiB 的 PNG。每批最多 32 MiB、256 个条目。'),
    h('button', { class: 'switch', role: 'switch', 'aria-checked': String(x.automatic), 'aria-label': autoLabel,
      'data-focus': 'handoff-auto', disabled: locked || (!enabled && !x.automatic), onclick: () => configure(x.peer, !x.automatic) })),
    x.peer && (s.paused || s.clipboard_paused || s.files_paused) && notice(t('Resume both channels to use handoff.', '请恢复两个同步通道以使用接力。')),
    x.peer && row(t('Send files or an image', '发送文件或图片'),
      t('Copy first, then press ' + shortcut + ' on this page.', '先复制，再在本页按 ' + shortcut + '。'),
      button(t('Send clipboard', '发送剪贴板'), () => run('send_handoff', { retry: false }), { disabled: !enabled, kind: 'primary' })),
    state && row(state, x.error,
      sending ? button(t('Cancel transfer', '取消发送'), () => run('cancel_handoff'), { disabled: busy })
        : ['failed', 'cancelled'].includes(x.phase) && x.items.length > 0 &&
          button(t('Retry batch', '重试整批'), () => run('send_handoff', { retry: true }), { disabled: !enabled })),
    batchMeters(x.items, x.done, x.phase === 'saved'),
    x.incoming_active && batchMeters(x.incoming, x.incoming_done, false),
    row(t('Inbox', '收件箱'), x.received === 'ready'
      ? t('Received and copied. Paste on this computer.', '已接收并写入剪贴板，可在本机粘贴。')
      : x.received === 'inbox' ? t('Saved without replacing your clipboard.', '已保存，未覆盖当前剪贴板。')
        : t('Independent copies. Delete them manually when finished.', '独立副本，使用完毕后请手动清理。'),
    button(t('Open Inbox', '打开收件箱'), () => run('open_inbox'), { disabled: busy })));
}
