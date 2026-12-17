import { button, empty, group, h, notice, row } from '../ui/dom.mjs';
import { icon } from '../ui/icons.mjs';

function search(label, value, update) {
  return h('label', { class: 'searchbar' }, icon('search'),
    h('input', { type: 'search', 'aria-label': label, placeholder: label, value,
      'data-focus': 'search', oninput: event => update(event.target.value) }));
}

export function clipboard(ctx) {
  const { t, s, heading, go, history, filter, filters, removeHistory, run, preview, when } = ctx;
  const term = filters.clipboard.toLocaleLowerCase().trim();
  const matches = history.data?.filter(entry =>
    entry.preview.toLocaleLowerCase().includes(term) ||
    (entry.kind === 'image' ? t('Image', '图片') : t('Text', '文本')).toLocaleLowerCase().includes(term));
  const groups = new Map();
  const today = new Date().toDateString();
  const yesterday = new Date();
  yesterday.setDate(yesterday.getDate() - 1);
  for (const entry of matches ?? []) {
    const date = new Date(entry.ts_ms);
    const day = date.toDateString();
    const label = day === today ? t('Today', '今天') : day === yesterday.toDateString()
      ? t('Yesterday', '昨天') : when(entry.ts_ms, { dateStyle: 'medium' });
    if (!groups.has(label)) groups.set(label, []);
    groups.get(label).push(entry);
  }
  return [
    heading(t('Clipboard', '剪贴板'), t('History is stored on this device.', '历史记录仅保存在本机。'),
      button(t('Privacy settings', '隐私设置'), () => go('privacy'), { symbol: 'shield' })),
    s?.history_paused && notice(t('History recording is paused. Existing entries remain available.', '历史记录已暂停。仍可使用已有条目。'), 'info'),
    s?.clipboard_dropped > 0 && notice(t(
      `${s.clipboard_dropped} clipboard updates were dropped from a full offline queue this session.`,
      `本次运行有 ${s.clipboard_dropped} 条剪贴板更新因离线队列已满而丢弃。`)),
    h('div', { class: 'actions' }, search(t('Search history', '搜索历史记录'), filters.clipboard, value => filter('clipboard', value)),
      button(t('Convert path', '转换路径'), ctx.pathPreview, { disabled: !s }),
      button(t('Clear history…', '清除历史…'), removeHistory, { kind: 'danger', disabled: !history.data?.length || ctx.busy })),
    history.error && notice(t('Could not load clipboard history. Retrying…', '无法读取剪贴板历史。正在重试…'), 'error'),
    !history.error && !history.data && notice(t('Loading history…', '正在读取历史记录…'), 'info'),
    matches?.length === 0 && empty('clipboard', history.data.length ? t('No matching entries', '没有匹配的条目') : t('No clipboard history', '暂无剪贴板历史'),
      history.data.length ? t('Try a different search.', '请尝试其他关键词。')
        : s?.history_paused ? t('Resume recording in Privacy settings to save new items.', '可在隐私设置中恢复记录。')
          : t('Copy text or an image and it will appear here if recording allows it.', '复制文本或图片后，符合记录规则的内容会显示在这里。')),
    [...groups].map(([label, entries]) => group(label, entries.map(entry => {
      const isImage = entry.kind === 'image';
      const type = isImage ? t('Image', '图片') : t('Text', '文本');
      const source = entry.source === 'local' ? t('This device', '本机') : t('Paired device', '配对设备');
      return row(h('div', { class: 'ellipsis', title: entry.preview }, entry.preview),
        [type, source, when(entry.ts_ms, { timeStyle: 'short' })].join(' · '),
        h('div', { class: 'actions' },
          isImage && button(t('Preview', '预览'), () => preview(entry), { symbol: 'image', compact: true, kind: 'plain', key: 'preview:' + entry.id }),
          button(t('Copy', '复制'), () => run('apply_history', { id: entry.id }, t('Copied to clipboard. Live sync can share this copy.', '已复制到剪贴板。此内容可能通过实时同步分享。')),
            { symbol: 'copy', kind: 'plain', key: 'copy:' + entry.id, disabled: ctx.busy })),
        isImage ? h('span', { class: 'thumbnail' }, icon('image', 18),
          h('canvas', { width: 60, height: 60, 'data-thumbnail': entry.id, 'aria-hidden': 'true' })) : 'text');
    }))),
  ];
}

function readableLog(t, message) {
  if (/^sync paused$/.test(message)) return t('Sync was paused.', '同步已暂停。');
  if (/^sync resumed$/.test(message)) return t('Sync was resumed.', '同步已恢复。');
  if (/^pairing window opened/.test(message)) return t('The pairing window opened.', '配对窗口已开启。');
  if (/^probe .*: offline$/.test(message)) return t('A paired device did not respond to a connection check.', '一台配对设备未回应连接检查。');
  if (/^probe .*: reachable$/.test(message)) return t('A paired device responded to a connection check.', '一台配对设备已回应连接检查。');
  if (/^paired with /.test(message)) return t('A device was paired.', '已配对一台设备。');
  if (/^removed paired device /.test(message)) return t('A paired device was removed.', '已移除一台配对设备。');
  return message;
}

export function logs(ctx) {
  const { t, s, heading, logs, filters, filter, run, copy, when } = ctx;
  const levels = { all: t('All levels', '全部等级'), error: t('Error', '错误'),
    warn: t('Warning', '警告'), info: t('Info', '信息'), debug: t('Debug', '调试') };
  const term = filters.logs.toLocaleLowerCase().trim();
  const shown = logs.data?.filter(event =>
    (filters.level === 'all' || filters.level === event.level) &&
    (event.message.toLocaleLowerCase().includes(term) || readableLog(t, event.message).toLocaleLowerCase().includes(term))).slice().reverse();
  return [
    heading(t('Diagnostics & logs', '诊断与日志'), t('Recent events from this session.', '查看本次运行的近期事件。'),
      button(t('Open log file', '打开日志文件'), () => run('open_log_contents'), { symbol: 'files', disabled: s?.log_file_enabled !== true || ctx.busy })),
    s?.log_file_enabled === false && notice(t('The disk log could not be opened. Recent events are held in memory.', '无法打开磁盘日志。近期事件仅保存在内存中。')),
    logs.error && notice(t('Could not load logs. Retrying…', '无法读取日志。正在重试…'), 'error'),
    !logs.error && !logs.data && notice(t('Loading logs…', '正在读取日志…'), 'info'),
    h('div', { class: 'actions' },
      search(t('Search logs', '搜索日志'), filters.logs, value => filter('logs', value)),
      h('select', { 'aria-label': t('Log level', '日志等级'), 'data-focus': 'log-level', onchange: event => filter('level', event.target.value) },
        Object.entries(levels).map(([level, name]) => h('option', { value: level, selected: filters.level === level }, name))),
      button(t('Copy results', '复制结果'), () => copy(shown.map(e => [new Date(e.ts_ms).toISOString(), e.level, e.message].join('  ')).join('\n')),
        { symbol: 'copy', disabled: !shown?.length }),
      button(t('Clear view', '清除视图'), () => run('clear_logs', {}, t('In-app log cleared. The disk log is kept.', '应用内日志已清除。磁盘日志已保留。')),
        { disabled: !logs.data?.length || ctx.busy })),
    ctx.logPath && h('details', { class: 'technical log-location', 'data-details': 'log-location' },
      h('summary', {}, t('Log file location', '日志文件位置')), h('code', { class: 'mono' }, ctx.logPath),
      button(t('Reveal in file manager', '在文件管理器中定位'), () => run('open_log_file'), { kind: 'plain', disabled: ctx.busy })),
    shown?.length === 0 && empty('logs', t('No events to show', '没有可显示的事件'),
      logs.data.length ? t('Try clearing the search or selecting another level.', '请清空搜索或选择其他日志等级。')
        : t('New events will appear here.', '新的事件会显示在这里。')),
    shown?.length > 0 && h('table', { class: 'log-grid' },
      h('thead', {}, h('tr', {}, [t('Time', '时间'), t('Level', '等级'), t('Event', '事件')].map(title => h('th', { scope: 'col' }, title)))),
      h('tbody', {}, shown.map(event => {
        const friendly = readableLog(t, event.message);
        return h('tr', {},
          h('td', { class: 'mono', title: when(event.ts_ms) }, when(event.ts_ms, { timeStyle: 'medium' })),
          h('td', { 'data-level': event.level }, levels[event.level] ?? event.level),
          h('td', {}, friendly === event.message ? h('span', { class: 'mono' }, event.message)
            : h('details', { 'data-details': event.ts_ms + ':' + event.level + ':' + event.message }, h('summary', {}, friendly), h('code', { class: 'mono' }, event.message))));
      }))),
  ];
}
