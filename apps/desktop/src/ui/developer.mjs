import { h, row, button, field, notice, group } from './dom.mjs';
import { icon } from './icons.mjs';
import { canSend } from '../pages/handoff.mjs';

export function developerDialogs(open, ipc) {
  async function mappings(ctx) {
    const { t } = ctx;
    const view = open(ctx, t('Path mappings', '路径映射'));
    if (!view) return;
    let maps;
    try { maps = await ipc.invoke('get_mappings'); }
    catch (error) { view.report(String(error), true); return; }
    const list = h('div');
    const mac = h('input', { required: true, placeholder: '/Users/alex/Projects', spellcheck: 'false' });
    const windows = h('input', { required: true, placeholder: 'D:\\Projects', spellcheck: 'false' });
    const save = async next => {
      view.lock(true);
      try {
        await ipc.invoke('save_mappings', { maps: next });
        maps = next;
        mac.value = windows.value = '';
        render();
        view.report(t('Saved on this computer.', '已保存到本机。'));
      } catch (error) { view.report(String(error), true); }
      finally { view.lock(false); mac.focus(); }
    };
    function render() {
      list.replaceChildren(...maps.map((m, i) => row(m.mac, m.windows,
        button(t('Remove', '移除'), event => {
          event.currentTarget.replaceWith(button(t('Confirm removal', '确认移除'),
            () => save(maps.filter((_, j) => i !== j)), { kind: 'danger' }));
        }, { kind: 'plain' }))));
    }
    view.body.replaceChildren(h('p', {}, t('Match two absolute folders. The longest matching folder wins. No files are moved.',
      '填写两台电脑上的绝对目录，优先匹配最具体的目录。不会移动文件。')), list,
      h('form', { onsubmit: e => {
        e.preventDefault();
        void save([...maps, { mac: mac.value, windows: windows.value }]);
      } }, field(t('Mac folder', 'Mac 目录'), mac), field(t('Windows folder', 'Windows 目录'), windows),
      h('div', { class: 'dialog-footer' }, button(t('Done', '完成'), () => view.finish()),
        h('button', { type: 'submit', class: 'button primary' }, t('Add mapping', '添加映射')))));
    render();
    mac.focus();
  }

  async function pathPreview(ctx) {
    const { t } = ctx;
    const view = open(ctx, t('Convert clipboard path', '转换剪贴板路径'));
    if (!view) return;
    const edit = button(t('Path mappings', '路径映射'), async () => {
      view.dialog.addEventListener('close', () => mappings(ctx), { once: true });
      await view.finish();
    });
    view.body.replaceChildren(h('p', {}, t('Reading the clipboard…', '正在读取剪贴板…')));
    try {
      const converted = await ipc.invoke('read_path');
      view.body.replaceChildren(h('code', { class: 'mono converted' }, converted),
        h('p', {}, t('Copying replaces your clipboard and may sync the new path.', '复制后会替换剪贴板内容，新路径可能同步到其他设备。')),
        h('div', { class: 'dialog-footer' }, edit,
          button(t('Copy converted path', '复制转换结果'), () => ctx.copy(converted), { kind: 'primary' })));
      view.body.querySelector('.primary').focus();
    } catch (e) {
      view.body.replaceChildren(notice(t('Copy a mapped path from the other system, then try again.',
        '请先复制另一系统上已配置映射的路径，再重试。')), h('p', {}, String(e)),
      h('div', { class: 'dialog-footer' }, edit));
    }
  }

  async function panel(ctx) {
    const { t, s } = ctx;
    if (!s) return;
    const view = open(ctx, t('Handoff panel', '接力面板'));
    if (!view) return;
    const results = h('div');
    const label = t('Search devices, files and clipboard', '搜索设备、文件和剪贴板');
    const input = h('input', { type: 'search', placeholder: label, 'aria-label': label,
      onkeydown: event => {
        if (event.key === 'Escape') {
          event.preventDefault();
          event.stopPropagation();
          void view.finish();
        }
      },
      oninput: () => render() });
    let history = [];
    const go = async (page) => { await view.finish(); ctx.go(page); };
    const act = async (command, args) => {
      view.lock(true);
      try {
        await ipc.invoke(command, args);
        await ctx.refresh();
        await view.finish(true);
        if (command !== 'apply_history') ctx.go('files');
      } catch (error) { view.report(String(error), true); }
      finally { view.lock(false); }
    };
    function render() {
      const q = input.value.toLocaleLowerCase().trim();
      const matches = text => text.toLocaleLowerCase().includes(q);
      const x = s.handoff;
      const peers = s.paired.filter(p => matches(p.name));
      const files = [...(x?.incoming ?? []), ...(x?.items ?? [])].filter(f => matches(f.name));
      const clips = history.filter(item => matches(item.preview));
      const sections = [];
      if (peers.length) sections.push(group(t('Devices', '设备'), peers.map(p => {
        const selected = p.id === x?.peer;
        const enabled = p.connected && p.handoff_capable;
        return row(p.name, !p.connected ? t('Offline', '离线') : !enabled ? t('Update required', '需要升级')
          : selected ? t('Handoff device', '接力设备') : t('Online', '在线'),
        selected ? button(t('Send files or image', '发送文件或图片'), () => act('send_handoff', { retry: false }), { disabled: !canSend(s) })
          : button(t('Select', '选择'), () => act('configure_handoff', { peer: p.id, automatic: false }),
            { disabled: !enabled || ['sent', 'sending', 'preparing'].includes(x?.phase), kind: 'plain' }));
      })));
      if (files.length) sections.push(group(t('Recent transfers', '最近传输'), files.slice(0, 12).map(f =>
        row(f.name, null, button(t('View transfers', '查看传输'), () => go('files'), { kind: 'plain' })))));
      if (clips.length) sections.push(group(t('Clipboard history', '剪贴板历史'),
        h('p', {}, t('Copies can sync with all paired devices.', '复制的内容可能同步到所有配对设备。')),
        clips.slice(0, 12).map(item => row(h('div', { class: 'ellipsis', title: item.preview }, item.preview), null,
          button(t('Copy', '复制'), () => act('apply_history', { id: item.id }), { kind: 'plain' })))));
      results.replaceChildren(...(sections.length ? sections : [h('p', {}, t('No results', '没有匹配的结果'))]));
    }
    view.body.replaceChildren(h('label', { class: 'searchbar' }, icon('search'), input), results);
    input.focus();
    render();
    try { history = await ipc.invoke('get_history'); render(); }
    catch (error) { view.report(String(error), true); }
  }
  return { mappings, pathPreview, panel };
}
