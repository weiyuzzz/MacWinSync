import { transferring } from '../status.mjs';
import { group, h } from '../ui/dom.mjs';

function size(n) {
  const i = n >= 1073741824 ? 3 : n >= 1048576 ? 2 : n >= 1024 ? 1 : 0;
  return Number((n / 1024 ** i).toFixed(1)) + ' ' + ['B', 'KiB', 'MiB', 'GiB'][i];
}

function meter(name, done, total, saved = false) {
  const value = Math.min(done, total);
  const pct = total ? Math.floor(100 * value / total) + '%' : '';
  const bytes = size(value) + ' / ' + size(total);
  return h('div', { class: 'transfer-meter', 'data-saved': String(saved) },
    h('div', { class: 'transfer-caption' },
      h('strong', { class: 'ellipsis', title: name }, name), h('small', {}, bytes), h('b', {}, pct)),
    total > 0 && h('progress', { max: total, value, 'aria-label': name, 'aria-valuetext': pct + ' · ' + bytes }));
}

export function batchMeters(items, done, saved) {
  let offset = 0;
  return items.map(item => {
    const bytes = Math.max(0, done - offset);
    offset += item.size;
    return !item.directory && meter(item.name, bytes, item.size, saved);
  });
}

export function transferProgress({ s, t }) {
  if (!transferring(s)) return null;
  const x = s.handoff;
  const peerName = id => s.paired.find(p => p.id === id)?.name ?? t('Device', '设备');
  const total = files => files.reduce((n, f) => n + f.size, 0);
  const send = t('Sending to ', '发送至 ');
  const receive = t('Receiving from ', '接收自 ');
  return group(t('Transfer progress', '传输进度'),
    x?.phase === 'preparing' && h('p', {}, t('Preparing files…', '正在准备文件…')),
    ['sending', 'sent'].includes(x?.phase) && meter(
      x.phase === 'sent' ? t('Sent · awaiting save confirmation', '已发送 · 等待对端确认保存') : send + peerName(x.peer),
      x.done, total(x.items)),
    x?.incoming_active && meter(receive + peerName(x.peer), x.incoming_done, total(x.incoming)),
    (s.folder_progress ?? []).map(file => meter(
      (s.paused || s.files_paused ? t('Paused · ', '已暂停 · ') : '') +
      (file.receiving ? receive : send) + peerName(file.peer) + ' · ' + file.path, file.done, file.total)));
}
