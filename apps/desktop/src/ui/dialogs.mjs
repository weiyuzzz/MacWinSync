import { peerStatus } from '../status.mjs';
import { platformName, statusLabel } from '../pages/sync.mjs';
import { button, copyButton, field, h, notice, row } from './dom.mjs';
import { icon } from './icons.mjs';
import { decodeImage } from './images.mjs';

export function createDialogs(ipc, origin) {
  let active;
  function open(ctx, title, { onClose } = {}) {
    if (active) return null;
    const { t } = ctx;
    const body = h('div');
    const message = h('div', { role: 'status', class: 'dialog-feedback' });
    const dialog = h('dialog', { 'aria-labelledby': 'dialog-title' });
    const nativeModal = typeof dialog.showModal === 'function';
    const appRoot = document.getElementById('app');
    const backdrop = nativeModal ? null : h('div', { class: 'legacy-backdrop' });
    const close = button(t('Close', '关闭'), () => finish(), { symbol: 'close', kind: 'plain', compact: true });
    dialog.append(h('div', { class: 'dialog-inner' },
      h('div', { class: 'dialog-head' }, h('h2', { id: 'dialog-title' }, title), close), body, message));
    let busy = false;
    const restore = document.activeElement;
    function lock(value) {
      busy = value;
      close.disabled = value;
      body.inert = value;
      dialog.setAttribute('aria-busy', String(value));
    }
    function report(text, failed = false) {
      message.replaceChildren(...(text ? [notice(text, failed ? 'error' : 'info')] : []));
    }
    async function finish(force = false) {
      if (busy && !force) return;
      if (onClose && !force) {
        lock(true);
        try { await onClose(); }
        catch (error) { report(String(error), true); return; }
        finally { lock(false); }
      }
      if (nativeModal) dialog.close();
      else {
        dialog.removeAttribute('open');
        dialog.dispatchEvent(new Event('close'));
      }
    }
    dialog.addEventListener('cancel', event => {
      event.preventDefault();
      void finish();
    });
    dialog.addEventListener('close', () => {
      active = null;
      dialog.remove();
      if (backdrop) {
        backdrop.remove();
        appRoot.removeAttribute('aria-hidden');
      }
      if (restore?.isConnected) restore.focus();
      else origin()?.focus({ preventScroll: true });
    });
    document.body.append(dialog);
    active = { body, report, finish, lock, close, dialog };
    if (nativeModal) dialog.showModal();
    else {
      // Older macOS WebKit has no showModal(). Keep the same focus order
      // and Escape behavior with a backdrop and local Tab handling.
      document.body.insertBefore(backdrop, dialog);
      appRoot.setAttribute('aria-hidden', 'true');
      dialog.classList.add('legacy-modal');
      dialog.setAttribute('open', '');
      dialog.setAttribute('role', 'dialog');
      dialog.setAttribute('aria-modal', 'true');
      dialog.setAttribute('tabindex', '-1');
      dialog.focus();
      dialog.addEventListener('keydown', event => {
        if (event.key === 'Escape') {
          event.preventDefault();
          void finish();
        }
        if (event.key !== 'Tab') return;
        const items = [...dialog.querySelectorAll('button:not(:disabled), input:not(:disabled), select:not(:disabled), summary')];
        if (!items.length) {
          event.preventDefault();
          return;
        }
        const first = items[0];
        const last = items[items.length - 1];
        if (event.shiftKey && document.activeElement === first) {
          event.preventDefault();
          last.focus();
        } else if (!event.shiftKey && document.activeElement === last) {
          event.preventDefault();
          first.focus();
        }
      });
    }
    return active;
  }

  function choice(ctx, label, detail, symbol, action) {
    return h('button', { type: 'button', class: 'choice', 'aria-label': label, onclick: action },
      icon(symbol, 21), h('span', { class: 'row-body' }, h('span', { class: 'row-title' }, label),
        h('span', { class: 'row-detail choice-detail' }, detail)), icon('arrow'));
  }

  function technical(ctx, title, value) {
    const { t } = ctx;
    if (!value) return row(title, t('Unknown', '未知'));
    return row(title, value.length > 36 ? h('details', { class: 'technical' },
      h('summary', { class: 'mono', title: value }, value.slice(0, 30) + '…'),
      h('code', { class: 'mono' }, value)) : h('code', { class: 'mono' }, value),
    copyButton(t('Copy ', '复制') + title, value, ctx.copy));
  }

  function fingerprint(ctx, value) {
    return value ? h('div', { class: 'fingerprint' },
      h('code', { class: 'mono' }, value), copyButton(ctx.t('Copy fingerprint', '复制指纹'), value, ctx.copy)) : null;
  }

  function pair(ctx, initial = 'choose', device) {
    const { t, s } = ctx;
    let mode = initial;
    let code = '';
    let incoming = false;
    let deadline = 0;
    let timer;
    let polling = false;
    const view = open(ctx, t('Add device', '添加设备'), { onClose: async () => {
      if (mode === 'show' && incoming) await ipc.invoke('cancel_pairing');
    } });
    if (!view) return;
    view.dialog.addEventListener('close', () => clearInterval(timer));
    function start(modeName, handler) {
      mode = modeName;
      view.report('');
      handler();
    }
    const cancel = () => button(t('Cancel', '取消'), () => view.finish());
    function choose() {
      view.body.replaceChildren(h('p', {}, t('Choose where the pairing code will appear.', '选择在哪台设备上显示配对码。')),
        choice(ctx, t('Connect to another device', '连接另一台设备'),
          t('Enter the code shown on the other device.', '输入另一台设备显示的配对码。'), 'devices', () => start('connect', connect)),
        choice(ctx, t('Show a pairing code', '显示配对码'),
          t('Allow another device to connect to this computer.', '允许另一台设备连接本机。'), 'key', () => start('show', () => show(true))),
        h('div', { class: 'dialog-footer' }, cancel()));
      view.body.querySelector('button')?.focus();
    }
    function connect() {
      const address = h('input', { name: 'ip', required: true, autocomplete: 'off', spellcheck: 'false',
        placeholder: '192.168.1.20', value: device?.addresses[0] ?? '' });
      const pin = h('input', { name: 'code', required: true, inputmode: 'numeric', autocomplete: 'off',
        pattern: '[0-9]{3}(?: |\\-)?[0-9]{3}', maxlength: 7, placeholder: '000 000' });
      const peers = s?.discovered ?? [];
      const discovered = peers.length > 0 && field(t('Nearby device', '附近设备'),
        h('select', { onchange: event => {
          address.value = peers.find(peer => peer.id === event.target.value)?.addresses[0] ?? '';
          if (address.value) pin.focus();
        } }, h('option', { value: '' }, t('Enter an IP address manually', '手动输入 IP 地址')),
        peers.map(peer => h('option', { value: peer.id, selected: device?.id === peer.id }, peer.name))));
      const form = h('form', { onsubmit: async event => {
        event.preventDefault();
        view.lock(true);
        view.report(t('Connecting to the other device…', '正在连接另一台设备…'));
        try {
          const result = await ipc.invoke('request_pairing', { ip: address.value.trim(), code: pin.value.replace(/[ -]/g, '') });
          if (!result.accepted) {
            view.report(result.reason || t('Pairing was declined. Check the code and generate a new one if it expired.',
              '配对被拒绝。请检查配对码，过期后请重新生成。'), true);
            return;
          }
          view.report('');
          view.body.replaceChildren(notice(t('Device paired.', '设备已配对。'), 'info'),
            h('p', {}, t('Compare this fingerprint with the one on the other device. If they differ, remove the device from Devices.',
              '请与另一台设备显示的指纹核对。若不一致，请到设备页面移除该设备。')),
            fingerprint(ctx, result.fingerprint),
            h('div', { class: 'dialog-footer' }, button(t('Done', '完成'), async () => {
              await view.finish(true);
              ctx.go('devices');
            }, { kind: 'primary' })));
          void ctx.refresh();
        } catch (error) {
          const reason = String(error);
          view.report(/timed? out|timeout/i.test(reason)
            ? t('Connection timed out. Check the network and the code on the other device.', '连接超时。请检查网络和另一台设备的配对码。')
            : t('Could not pair. ', '无法配对。') + reason, true);
        } finally {
          view.lock(false);
          view.body.querySelector('button.primary')?.focus();
        }
      } }, h('p', {}, t('Open the pairing code on the other device, then enter it here.', '在另一台设备上打开配对码，然后在此输入。')),
      discovered, field(t('IP address', 'IP 地址'), address),
      field(t('Six-digit code', '六位配对码'), pin),
      h('div', { class: 'dialog-footer' },
        button(t('Back', '返回'), () => start('choose', choose), { kind: 'plain' }),
        cancel(), h('button', { type: 'submit', class: 'button primary' }, t('Pair device', '配对设备'))));
      view.body.replaceChildren(form);
      (device ? pin : address).focus();
    }

    async function show(generate) {
      clearInterval(timer);
      view.lock(true);
      view.report(t('Reading pairing information…', '正在读取配对信息…'));
      try {
        code = await ipc.invoke(generate ? 'allow_pairing' : 'show_pairing_code');
        incoming = Boolean(code);
        const remaining = generate ? 60 : (await ipc.invoke('get_status')).pairing_seconds_left;
        deadline = Date.now() + remaining * 1000;
        const print = h('div', { class: 'pair-code' });
        const time = h('p', { class: 'pair-time' });
        const progress = h('progress', { max: 60, 'aria-label': t('Pairing time remaining', '剩余配对时间') });
        const identity = h('div');
        const renderCode = () => {
          const seconds = code ? Math.max(0, Math.ceil((deadline - Date.now()) / 1000)) : 0;
          print.textContent = seconds ? code.replace(/[- ]/g, '').replace(/^(...)/, '$1 ') : '—';
          time.textContent = seconds ? t(`Expires in ${seconds}s`, `${seconds} 秒后过期`)
            : t('Pairing code is inactive', '配对码未启用');
          progress.value = seconds;
          progress.hidden = !seconds;
        };
        view.body.replaceChildren(h('p', {}, t('Enter this code on the device you want to pair. Share it only with someone you trust.',
          '请在要配对的设备上输入此码，并仅向可信对象分享。')),
        print, time, progress,
        technical(ctx, t('This device’s IP', '本机 IP'), s?.local_addresses?.join(', ')),
        h('p', { class: 'section-note' }, t('Verify the certificate fingerprint on the other device.', '请在另一台设备上核对证书指纹。')),
        identity,
        h('div', { class: 'dialog-footer' }, cancel(),
          button(code ? t('Generate new code', '重新生成配对码') : t('Generate code', '生成配对码'), () => show(true), { kind: 'primary' })));
        renderCode();
        view.report('');
        timer = setInterval(async () => {
          renderCode();
          if (!code || polling) return;
          polling = true;
          const previous = code;
          try {
            const current = await ipc.invoke('show_pairing_code');
            if (!view.dialog.hasAttribute('open') || code !== previous) return;
            if (!current) {
              code = '';
              incoming = false;
              clearInterval(timer);
              renderCode();
              if (Date.now() >= deadline - 1100) {
                view.report(t('The code expired. Generate a new code to try again.', '配对码已过期，请生成新码后重试。'));
              } else {
                const latest = await ipc.invoke('get_status');
                const added = latest.paired.some(peer => !s?.paired.some(previous => previous.id === peer.id));
                view.report(added ? t('Device paired.', '设备已配对。')
                  : t('The pairing window closed. Check the paired devices list.', '配对窗口已关闭，请查看已配对设备列表。'));
              }
              void ctx.refresh();
            } else if (current !== previous) {
              await show(false);
            }
          } catch (error) {
            view.report(t('Could not verify the pairing code. ', '无法验证配对码。') + String(error), true);
          } finally { polling = false; }
        }, 1000);
        try {
          const value = await ipc.invoke('get_own_fingerprint');
          identity.replaceChildren(fingerprint(ctx, value));
        } catch (error) {
          view.report(t('Could not read the certificate fingerprint. ', '无法读取证书指纹。') + String(error), true);
        }
      } catch (error) { view.report(String(error), true); }
      finally { view.lock(false); view.body.querySelector('button.primary')?.focus(); }
    }

    if (initial === 'show') void show(false);
    else if (initial === 'connect') connect();
    else choose();
  }

  function confirm(ctx, title, description, label, action) {
    const view = open(ctx, title);
    if (!view) return;
    const cancel = button(ctx.t('Cancel', '取消'), () => view.finish());
    view.body.append(h('p', {}, description),
      h('div', { class: 'dialog-footer' }, cancel, button(label, async () => {
        view.lock(true);
        try { await action(); await view.finish(true); }
        catch (error) { view.report(String(error), true); }
        finally { view.lock(false); }
      }, { kind: 'danger' })));
    cancel.focus();
  }

  async function detail(ctx, peer) {
    const { t, s, when } = ctx;
    const view = open(ctx, peer?.name ?? s.device_name);
    if (!view) return;
    const value = h('div', { class: 'detail-certificate' });
    const state = peer && peerStatus(peer, s.reconnecting);
    view.body.append(...[row(t('Operating system', '操作系统'), platformName(t, peer ? peer.platform : s.platform)),
      technical(ctx, 'Device ID', peer?.id ?? s.device_id),
      technical(ctx, t('IP addresses', 'IP 地址'), (peer?.addresses ?? s.local_addresses)?.join(', ')),
      value, peer && row(t('Connection', '连接'), statusLabel(t, state)),
      peer ? row(t('Live connections', '实时连接数'), String(peer.live_sockets ?? '—')) : null,
      peer?.last_seen_ms ? row(t('Last seen', '最近出现'), when(peer.last_seen_ms)) : null,
      peer?.last_sync_ms ? row(t('Last clipboard sync', '最近剪贴板同步'), when(peer.last_sync_ms)) : null,
      peer?.checked_at_ms ? row(t('Last connection check', '最近连接检查'), when(peer.checked_at_ms)) : null,
      peer?.clipboard_wait_ms > 0 ? row(t('Clipboard queue delay', '剪贴板排队延迟'), peer.clipboard_wait_ms + ' ms') : null,
      peer && h('div', { class: 'dialog-footer' }, button(t('Remove device…', '移除设备…'), () => {
        view.dialog.addEventListener('close', () => confirm(ctx,
          t('Remove this device?', '移除此设备？'),
          t(`${peer.name} will lose its pairing with this computer. Pair it again to restore sync.`,
            `将解除与 ${peer.name} 的配对。重新配对后可恢复同步。`),
          t('Remove device', '移除设备'), async () => {
            await ipc.invoke('remove_peer', { id: peer.id });
            await ctx.refresh();
          }), { once: true });
        void view.finish(true);
      }, { kind: 'danger' }))].filter(Boolean));
    try {
      const cert = peer ? peer.fingerprint : await ipc.invoke('get_own_fingerprint');
      value.append(technical(ctx, t('Certificate fingerprint', '证书指纹'), cert));
    } catch (error) { view.report(String(error), true); }
  }

  function folder(ctx) {
    const { t } = ctx;
    const view = open(ctx, t('Change sync folder', '更换同步目录'));
    if (!view) return;
    const input = h('input', { name: 'path', value: ctx.s.sync_folder, required: true, spellcheck: 'false' });
    async function save(command, args) {
      view.lock(true);
      try {
        await ipc.invoke(command, args);
        await ctx.refresh();
        await view.finish(true);
      } catch (error) {
        if (String(error) !== 'no folder selected') {
          view.report(t('Could not change the sync folder. ', '无法更换同步目录。') + String(error), true);
        }
      } finally { view.lock(false); }
    }
    view.body.append(h('p', {}, t('MacWinSync will use the new folder. Existing files will stay where they are.', 'MacWinSync 将使用新目录，已有文件会保留在原位置。')),
      h('form', { onsubmit: event => {
        event.preventDefault();
        void save('set_sync_folder', { path: input.value.trim() });
      } }, field(t('Absolute folder path', '文件夹绝对路径'), input),
      h('div', { class: 'dialog-footer' },
        button(t('Browse…', '浏览…'), () => save('pick_sync_folder'), { symbol: 'files' }),
        h('button', { class: 'button primary', type: 'submit' }, t('Use this folder', '使用该目录')))));
    input.focus();
  }

  async function preview(ctx, entry) {
    const { t } = ctx;
    const view = open(ctx, t('Image preview', '图片预览'));
    if (!view) return;
    view.body.append(h('p', {}, entry.preview));
    view.report(t('Loading image…', '正在读取图片…'));
    try {
      const png = await ipc.invoke('get_history_image', { id: entry.id });
      const bitmap = await decodeImage(png);
      const scale = Math.min(1, 400 / bitmap.width, 260 / bitmap.height);
      const canvas = h('canvas', { width: Math.max(1, Math.round(bitmap.width * scale)), height: Math.max(1, Math.round(bitmap.height * scale)), class: 'image-preview', role: 'img', 'aria-label': entry.preview });
      canvas.getContext('2d').drawImage(bitmap, 0, 0, canvas.width, canvas.height);
      bitmap.close();
      view.body.append(canvas);
      view.report('');
    } catch (error) { view.report(t('Could not load the image. ', '无法读取图片。') + String(error), true); }
  }

  function input(ctx) {
    const { t, s } = ctx;
    const mac = s.platform === 'macos';
    const view = open(ctx, mac ? t('Allow control of this Mac', '允许控制这台 Mac') : t('Control a Mac', '控制 Mac'));
    if (!view) return;
    const peers = s.paired.filter(item => item.connected);
    const device = h('select', { required: true }, peers.map(peer =>
      h('option', { value: peer.id }, peer.name + ' · ' + peer.fingerprint.slice(0, 12))));
    const mode = h('select', {}, mac
      ? [h('option', { value: 'swap' }, t('Left Ctrl → Command', '左 Ctrl → Command')),
        h('option', { value: 'native' }, t('Keep Ctrl as Control', 'Ctrl 保持为 Control'))]
      : [h('option', { value: 'right' }, t('Right of this PC', '在本机右侧')),
        h('option', { value: 'left' }, t('Left of this PC', '在本机左侧'))]);
    const start = h('button', { class: 'button primary', type: 'submit' },
      mac ? t('Allow once', '允许一次') : t('Start control', '开始控制'));
    async function submit(event) {
      event.preventDefault();
      view.lock(true);
      view.report(mac ? '' : t('Connecting to Mac…', '正在连接 Mac…'));
      try {
        await ipc.invoke('start_input', { id: device.value, swap: mode.value === 'swap', macLeft: mode.value === 'left' });
        await view.finish(true);
        await ctx.refresh();
      } catch (error) {
        const reason = String(error).replace(/^Error: /, '');
        view.report(({
          accessibility: t('In System Settings → Privacy & Security → Accessibility, enable MacWinSync, then try again.',
            '请在系统设置 → 隐私与安全性 → 辅助功能中允许 MacWinSync，再重试。'),
          offline: t('Reconnect both devices and resume sync.', '请重新连接两台设备并恢复同步。'),
          not_ready: t('On the Mac, update MacWinSync and allow this PC in Devices. Then try again.',
            '请在 Mac 上更新 MacWinSync，在“设备”中允许这台电脑控制，然后重试。'),
        })[reason] ?? reason, true);
      } finally { view.lock(false); if (view.dialog.isConnected && view.dialog.hasAttribute('open')) device.focus(); }
    }
    view.body.append(h('p', {}, mac
      ? t('The selected PC can move the pointer, type and open apps. Start control on Windows within 60 seconds.',
        '所选电脑可以移动鼠标、输入文字和打开应用。请在 60 秒内从 Windows 发起控制。')
      : t('Allow this PC on the Mac first. Cross the shared edge to switch screens. Press F12 while controlling the Mac to stop.',
        '先在 Mac 上允许这台电脑控制。移动到相邻边缘可切换屏幕。控制 Mac 时，在 Windows 按 F12 结束。')),
      h('form', { onsubmit: submit },
        field(mac ? t('Windows PC', 'Windows 电脑') : 'Mac', device,
          t('Verify the name and fingerprint.', '继续前请核对设备名称和指纹。')),
        field(mac ? t('Keyboard mapping', '键位映射') : t('Mac position', 'Mac 位置'), mode,
          mac ? t('Right Ctrl stays Control for terminal shortcuts.', '右 Ctrl 保留为 Control，可用于终端快捷键。') : null),
        h('div', { class: 'dialog-footer' }, button(t('Cancel', '取消'), () => view.finish()), start)));
    device.focus();
  }

  return { pair, detail, confirm, folder, preview, input, get active() { return Boolean(active); } };
}
