import { peerStatus } from '../status.mjs';
import { platformName, statusLabel } from '../pages/sync.mjs';
import { button, copyButton, field, h, notice, row } from './dom.mjs';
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

  function modes(labels, select) {
    const buttons = labels.map((label, index) => button(label, () => select(index)));
    const bar = h('div', { class: 'share-tabs' }, buttons);
    return { bar, set(index) {
      buttons.forEach((item, i) => item.setAttribute('aria-pressed', String(i === index)));
    } };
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

  function pair(ctx, initial = 'connect', device) {
    const { t, s } = ctx;
    let mode = initial;
    let code = '';
    let incoming = false;
    let deadline = 0;
    let timer;
    let polling = false;
    let generation = 0;
    const view = open(ctx, t('Add device', '添加设备'), { onClose: async () => {
      if (mode === 'show' && incoming) await ipc.invoke('cancel_pairing');
    } });
    if (!view) return;
    view.dialog.addEventListener('close', () => clearInterval(timer));
    const cancel = () => button(t('Cancel', '取消'), () => view.finish());
    let nearby = s?.discovered ?? [];
    let chosen = device ?? (nearby.length === 1 ? nearby[0] : null);
    let manual = !chosen && !nearby.length;
    let manualIP = '';
    view.dialog.classList.add('pairing-dialog');
    const tabs = modes([t('Enter code', '输入配对码'), t('Show a pairing code', '显示配对码')], async index => {
      if (index === 1) {
        if (mode === 'show') return;
        mode = 'show';
        view.updateNearby = undefined;
        await show(true);
      } else if (mode === 'show') {
        view.lock(true);
        try {
          if (incoming) await ipc.invoke('cancel_pairing');
          ++generation;
          clearInterval(timer);
          incoming = false;
          code = '';
          mode = 'connect';
          view.lock(false);
          connect();
        } catch (error) { view.report(String(error), true); }
        finally { view.lock(false); }
      }
    });

    function paired(value, peerFingerprint = value) {
      view.updateNearby = undefined;
      mode = 'paired';
      view.report('');
      const setup = button(t('Set up input…', '设置键鼠…'), async () => {
        view.lock(true);
        try {
          const latest = await ipc.invoke('get_status');
          const peer = latest.paired.find(p => p.fingerprint === peerFingerprint);
          if (!peer) throw new Error(t('Check the paired device list.', '请检查已配对设备列表。'));
          view.dialog.addEventListener('close', () => ctx.setupPeer(peer, latest), { once: true });
          await view.finish(true);
          ctx.go('devices');
        } catch (error) { view.report(String(error), true); }
        finally { view.lock(false); }
      });
      view.body.replaceChildren(notice(t('Device paired.', '设备已配对。'), 'info'),
        h('p', {}, t('Compare this fingerprint on both computers. If it differs, remove the device from Devices.',
          '请核对两台电脑上的指纹。若不一致，请在设备页移除该设备。')),
        fingerprint(ctx, value),
        h('div', { class: 'dialog-footer' }, peerFingerprint && ['macos', 'windows'].includes(s.platform) && setup,
          button(t('Done', '完成'), async () => {
            await view.finish(true);
            ctx.go('devices');
          }, { kind: 'primary' })));
      void ctx.refresh();
    }

    function connect() {
      view.report('');
      tabs.set(0);
      const address = h('input', { name: 'ip', required: true, autocomplete: 'off', spellcheck: 'false',
        placeholder: '192.168.1.20', value: manualIP, oninput: e => { manualIP = e.target.value; } });
      const pin = h('input', { name: 'code', required: true, inputmode: 'numeric', autocomplete: 'off',
        pattern: '[0-9]{6}', placeholder: '000 000',
        oninput: () => { pin.value = pin.value.replace(/[\s-]/g, ''); } });
      const picker = h('select', { required: true });
      const ipField = field(t('IP address', 'IP 地址'), address);
      const target = field(t('Nearby device', '附近设备'), picker);
      function renderTargets() {
        const options = nearby.map(peer => h('option', { value: 'peer:' + peer.id },
          peer.name + ' · ' + peer.addresses[0]));
        picker.replaceChildren(h('option', { value: '', disabled: true }, t('Choose a device', '选择设备')),
          ...options, h('option', { value: 'manual' }, t('Enter an IP address manually', '手动输入 IP 地址')));
        picker.value = chosen ? 'peer:' + chosen.id : manual ? 'manual' : '';
        target.hidden = !nearby.length;
        picker.disabled = !nearby.length;
        ipField.hidden = address.disabled = !manual;
      }
      picker.onchange = () => {
        chosen = nearby.find(peer => 'peer:' + peer.id === picker.value);
        manual = !chosen;
        pin.value = '';
        view.report('');
        renderTargets();
        (manual ? address : pin).focus();
      };
      view.updateNearby = peers => {
        if (JSON.stringify(nearby) === JSON.stringify(peers) || view.dialog.getAttribute('aria-busy') === 'true') return;
        nearby = peers;
        if (chosen && !peers.some(p => p.id === chosen.id && p.name === chosen.name && p.addresses[0] === chosen.addresses[0])) {
          chosen = null;
          pin.value = '';
          manual = !nearby.length;
          view.report(t('Device changed. Select it again or enter its IP.', '设备信息已变化，请重新选择或手动输入 IP。'), true);
        } else if (!chosen && !manualIP && !pin.value && picker.disabled && peers.length === 1) {
          chosen = peers[0];
          manual = false;
          if (document.activeElement === address) pin.focus();
        }
        if (!nearby.length) manual = true;
        renderTargets();
      };
      renderTargets();
      const form = h('form', { onsubmit: async event => {
        event.preventDefault();
        view.lock(true);
        view.report(t('Connecting to the other device…', '正在连接另一台设备…'));
        try {
          const result = await ipc.invoke('request_pairing', { ip: manual ? address.value.trim() : chosen.addresses[0], code: pin.value });
          if (!result.accepted) {
            view.report(result.reason || t('Pairing was declined. Check the code and generate a new one if it expired.',
              '配对被拒绝。请检查配对码，过期后请重新生成。'), true);
            return;
          }
          paired(result.fingerprint);
        } catch (error) {
          const reason = String(error);
          view.report(/timed? out|timeout/i.test(reason)
            ? t('Connection timed out. Check the network and the code on the other device.', '连接超时。请检查网络和另一台设备的配对码。')
            : t('Could not pair. ', '无法配对。') + reason, true);
        } finally {
          view.lock(false);
          if (mode === 'paired') view.body.querySelector('button.primary')?.focus();
          else { pin.focus(); pin.select(); }
        }
      } }, h('p', {}, t('On the other computer, open Add device and select Show a pairing code.',
        '在另一台电脑点“添加设备”，选择“显示配对码”。')),
      target, ipField, field(t('Six-digit code', '六位配对码'), pin),
      h('div', { class: 'dialog-footer' }, cancel(),
        h('button', { type: 'submit', class: 'button primary' }, t('Pair device', '配对设备'))));
      view.body.replaceChildren(tabs.bar, form);
      (chosen ? pin : manual ? address : picker).focus();
    }

    async function show(generate) {
      const currentGeneration = ++generation;
      let ownFingerprint;
      clearInterval(timer);
      tabs.set(1);
      view.body.replaceChildren(tabs.bar);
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
        view.body.replaceChildren(tabs.bar, h('p', {}, t('On the other computer, select this device and enter the code.',
          '在另一台电脑上选择本机并输入下方配对码。请仅与可信设备配对。')),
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
            if (!view.dialog.hasAttribute('open') || generation !== currentGeneration || code !== previous) return;
            if (!current) {
              code = '';
              incoming = false;
              clearInterval(timer);
              renderCode();
              const latest = await ipc.invoke('get_status');
              if (!view.dialog.hasAttribute('open') || generation !== currentGeneration) return;
              const added = latest.paired.filter(peer => !s?.paired.some(previous => previous.id === peer.id));
              if (added.length === 1 && ownFingerprint) {
                paired(ownFingerprint, added[0].fingerprint);
                view.body.querySelector('button.primary')?.focus();
              } else {
                view.report(Date.now() >= deadline - 1100
                  ? t('The code expired. Generate a new code to try again.', '配对码已过期，请生成新码后重试。')
                  : t('The pairing window closed. Check the paired devices list.', '配对窗口已关闭，请查看已配对设备列表。'));
                void ctx.refresh();
              }
            } else if (current !== previous) {
              await show(false);
            }
          } catch (error) {
            view.report(t('Could not verify the pairing code. ', '无法验证配对码。') + String(error), true);
          } finally { polling = false; }
        }, 1000);
        try {
          ownFingerprint = await ipc.invoke('get_own_fingerprint');
          identity.replaceChildren(fingerprint(ctx, ownFingerprint));
        } catch (error) {
          view.report(t('Could not read the certificate fingerprint. ', '无法读取证书指纹。') + String(error), true);
        }
      } catch (error) {
        view.report(String(error), true);
        view.body.append(button(t('Try again', '重试'), () => show(true), { kind: 'primary' }));
      } finally { view.lock(false); view.body.querySelector('button.primary')?.focus(); }
    }

    if (initial === 'show') void show(false);
    else connect();
  }

  function confirm(ctx, title, description, label, action, kind = 'danger') {
    const view = open(ctx, title);
    if (!view) return;
    const cancel = button(ctx.t('Cancel', '取消'), () => view.finish());
    view.body.append(h('p', {}, description),
      h('div', { class: 'dialog-footer' }, cancel, button(label, async () => {
        view.lock(true);
        try { await action(); await view.finish(true); }
        catch (error) { view.report(String(error), true); }
        finally { view.lock(false); }
      }, { kind })));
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

  function sharing(ctx, selected) {
    const { t, s } = ctx;
    const view = open(ctx, t('Layout and permissions', '屏幕排列与权限'));
    if (!view) return;
    const device = h('select', {}, s.paired.map(p => h('option', {value:p.id}, p.name+' · '+p.fingerprint.slice(0,12))));
    const peer = () => s.paired.find(p => p.id===device.value);
    const preferred = selected ?? s.sharing;
    if (s.paired.some(p => p.id === preferred?.id && p.fingerprint === preferred.fingerprint)) device.value = preferred.id;
    const role = h('select', {}, [
      t('Ask every time', '每次询问'),t('Always allow this device to control me','始终允许此设备控制本机'),
      t('Connect to this device at launch','启动时自动控制此设备')
    ].map((label,i)=>h('option',{value:i},label)));
    const number=(min,max)=>h('input',{type:'number',min,max,required:true});
    const dwell=number(0,500), speed=number(25,300);
    const files=h('input',{type:'checkbox'}), clip=h('input',{type:'checkbox'}), swap=h('input',{type:'checkbox'});
    const side=h('select',{},[t('Right','右侧'),t('Left','左侧'),t('Above','上方'),t('Below','下方')].map((v,i)=>h('option',{value:i},v)));
    const remote=h('span',{class:'remote-screen'},t('Remote','对端'));
    const map=h('div',{class:'display-map'},h('span',{},t('This device','本机')),remote);
    function paint(){map.dataset.side=side.value;}
    side.onchange=paint;
    remote.onpointerdown=e=>{remote.setPointerCapture(e.pointerId);};
    remote.onpointermove=e=>{
      if(!remote.hasPointerCapture(e.pointerId))return;
      const box=map.getBoundingClientRect();
      const x=e.clientX-box.left-box.width/2,y=e.clientY-box.top-box.height/2;
      side.value=String(Math.abs(x)>Math.abs(y)?(x>0?0:1):(y<0?2:3));
      paint();
    };
    const updateFiles=()=>{clip.disabled=!files.checked;if(!files.checked)clip.checked=false;};
    files.onchange=updateFiles;
    function load(){
      const p=s.sharing?.id===device.value && s.sharing.fingerprint===peer().fingerprint?s.sharing:{};
      role.selectedIndex=p.allow?1:p.connect?2:0;
      dwell.value=p.dwell??100;speed.value=p.speed??100;side.value=p.side??0;
      files.checked=!!p.files;clip.checked=!!p.clipboard_files;swap.checked=p.swap!==false;
      paint();updateFiles();role.onchange();
    }
    device.onchange = load;
    async function save(clear){
      const options={id:clear?'':device.value,fingerprint:peer().fingerprint,allow:role.value==='1',connect:role.value==='2',
        files:files.checked,clipboard_files:clip.checked,swap:swap.checked,side:+side.value,dwell:+dwell.value,speed:+speed.value};
      view.lock(true);
      try{
        await ipc.invoke('configure_sharing',{options});
        await view.finish(true);await ctx.refresh();
      }catch(e){view.report(String(e),true);}
      finally{view.lock(false);}
    }
    const check=(input,label)=>h('label',{class:'share-check'},input,label);
    const guidance = h('small', { class: 'role-hint' });
    role.onchange = () => {
      guidance.textContent = [
        t('Approve each new session. After a disconnect, the same session can reconnect for up to 12 hours.',
          '每次新会话都需确认。已有会话断线后可在 12 小时内自动重连。'),
        t('This device can type and open apps without asking. Choose “Connect at launch” on the other computer.',
          '对方可免确认输入和打开应用。在对方电脑选择“启动时自动控制此设备”。'),
        t('On the other computer, always allow this device to control it. Enable launch at login on both computers for automatic startup.',
          '请在对方电脑选择“始终允许此设备控制本机”。要在登录后自动连接，请在两端开启登录自启。'),
      ][role.selectedIndex];
    };
    load();
    const panels = [
      h('div', {}, field(t('Control permission','控制权限'),role), guidance,
        s.platform==='macos' && check(swap,t('Map Command and Ctrl in both directions','双向映射 Command 与 Ctrl')),
        check(files,t('Send and receive files with this device','允许与该设备互传文件')),
        check(clip,t('Share copied files and allow pasting','共享复制的文件并允许粘贴')),
        h('p',{},t('Incoming files save to Downloads/MacWinSync. Confirm each outgoing selection.','收到的文件保存到下载/MacWinSync。每次发送前请核对清单。'))),
      h('div', {}, map,field(t('Drag the remote screen or select its position','拖动对端屏幕或选择位置'),side),
        h('div',{class:'share-numbers'},field(t('Edge delay (ms)','边缘停留 (ms)'),dwell),field(t('Speed (%)','速度 (%)'),speed)))
    ];
    const tabs = modes([t('Permissions','权限'),t('Screen layout','屏幕排列')], choose);
    function choose(n){
      tabs.set(n);
      panels.forEach((panel,i)=>{panel.hidden=i!==n;});
    }
    choose(0);
    for(const n of [dwell,speed]) n.oninvalid=()=>choose(1);
    view.dialog.classList.add('sharing-dialog');
    view.body.append(h('form',{onsubmit:e=>{e.preventDefault();void save(false);}},
      field(t('Paired device','配对设备'),device,t('Saving replaces previous permissions and stops current sharing.','保存将替换原设备权限并停止当前共享。')),
      tabs.bar,panels,
      h('div',{class:'dialog-footer'},s.sharing?.id && button(t('Revoke','撤销授权'),()=>save(true)),button(t('Cancel','取消'),()=>view.finish()),
        h('button',{type:'submit',class:'button primary'},t('Save','保存')))));
    device.focus();
  }

  function input(ctx) {
    const { t, s } = ctx;
    const view = open(ctx, t('Mouse and keyboard', '鼠标与键盘'));
    if (!view) return;
    const peers = s.paired.filter(item => item.connected);
    const device = h('select', { required: true }, peers.map(peer =>
      h('option', { value: peer.id }, peer.name + ' · ' + peer.fingerprint.slice(0, 12))));
    const position = h('select', {}, [
      t('Right', '右侧'), t('Left', '左侧'), t('Above', '上方'), t('Below', '下方'),
    ].map((name, i) => h('option', { value: i }, name)));
    const mapping = h('select', {},
      h('option', { value: 'swap' }, t('Left Ctrl → Command', '左 Ctrl → Command')),
      h('option', { value: 'native' }, t('Keep Ctrl as Control', 'Ctrl 保持为 Control')));
    const restore = () => {
      const peer = peers.find(item => item.id === device.value);
      const saved = s.sharing?.id === peer?.id && s.sharing?.fingerprint === peer?.fingerprint ? s.sharing : null;
      position.selectedIndex = saved?.side ?? 0;
      mapping.selectedIndex = Number(saved?.swap === false);
    };
    if (peers.some(p => p.id === s.sharing?.id && p.fingerprint === s.sharing.fingerprint)) device.value = s.sharing.id;
    device.onchange = restore;
    restore();
    const start = h('button', { class: 'button primary', type: 'submit' });
    const settings = h('div');
    const hint = h('p');
    let control = true;
    const direction = modes([t('Control other computer', '控制对方'), t('Allow control', '允许对方控制')], choose);
    function choose(index) {
      control = index === 0;
      direction.set(index);
      view.report('');
      settings.replaceChildren();
      if (control) {
        settings.append(field(t('Other screen position', '对方屏幕位置'), position,
          t('Move to this edge to switch screens. Press F12 during control to stop.', '鼠标移到该边缘即可跨屏，控制时按 F12 结束。')));
      } else if (s.platform === 'macos') {
        settings.append(field(t('Keyboard mapping', '键位映射'), mapping,
          t('Right Ctrl stays Control for terminal shortcuts.', '右 Ctrl 保留为 Control，可用于终端快捷键。')));
      }
      hint.textContent = control
        ? t('Approve on the other computer if prompted. Sharing reconnects for up to 12 hours after a disconnect.',
          '若有提示，请在对方电脑确认。断线后 12 小时内自动重连。')
        : t('Start control on the other computer within 60 seconds. It can type and open apps here, and reconnect for up to 12 hours after a disconnect.',
          '请在 60 秒内从对方电脑发起控制。对方可在本机输入、打开应用，断线后 12 小时内可自动重连。');
      start.textContent = control ? t('Start control', '开始控制') : t('Allow once', '允许一次');
    }
    choose(0);
    async function submit(event) {
      event.preventDefault();
      view.lock(true);
      view.report(!control ? '' : t('Waiting for the other computer…', '正在等待对方电脑…'));
      try {
        await ipc.invoke('start_input', { id: device.value, swap: mapping.value === 'swap', macLeft: position.selectedIndex === 1, control, side: position.selectedIndex });
        await view.finish(true);
        await ctx.refresh();
      } catch (error) {
        const reason = String(error).replace(/^Error: /, '');
        view.report(({
          accessibility: t('In System Settings → Privacy & Security → Accessibility, enable MacWinSync. If already on, quit MacWinSync from the menu bar and reopen it.',
            '请在“系统设置 → 隐私与安全性 → 辅助功能”中允许 MacWinSync。若已开启，请从菜单栏退出应用后重新打开。'),
          device_control: t('Enable MacWinSync in Privacy & Security → Device Control & Data Access. Already on? Quit from the menu bar and reopen from Applications.',
            '请在“隐私与安全性 → 设备控制和数据访问”中允许 MacWinSync。若已开启，从菜单栏退出后再从“应用程序”打开。'),
          app_protection: t('Check MacWinSync in Privacy & Security → System & App Protection Override. Control across apps requires broad access. Grant it only if you trust this app.',
            '请在“隐私与安全性 → 系统与 App 保护覆盖”中检查 MacWinSync。跨应用控制需要较高权限，请仅在信任此应用时授权。'),
          mac_locked: t('Unlock this Mac and try again.', '请先解锁这台 Mac，再重试。'),
          mac_session_unavailable: t('Could not check whether this Mac is locked. Sign in on this Mac and reopen MacWinSync.',
            '无法确认这台 Mac 是否已解锁。请在本机登录桌面后，退出并重新打开 MacWinSync。'),
          desktop_unavailable: t('Return to the Windows desktop and try again.', '请返回 Windows 桌面后重试。'),
          invalid_side: t('Select a screen position and try again.', '请重新选择屏幕位置后重试。'),
          offline: t('Reconnect both devices and resume sync.', '请重新连接两台设备并恢复同步。'),
          not_ready: t('Check both app versions, unlock the other computer and check its control permissions. Retry and approve the request.',
            '请核对两端版本，解锁对方电脑并检查控制权限，再重试并确认请求。'),
        })[reason] ?? reason, true);
      } finally { view.lock(false); if (view.dialog.isConnected && view.dialog.hasAttribute('open')) device.focus(); }
    }
    view.body.append(direction.bar, h('form', { onsubmit: submit },
      field(t('Paired device', '已配对设备'), device, t('Verify the name and fingerprint.', '请核对设备名称和指纹。')),
      settings, hint,
      h('div', { class: 'dialog-footer' }, button(t('Cancel', '取消'), () => view.finish()), start)));
    device.focus();
  }

  return { pair, detail, confirm, folder, preview, input, sharing, updateNearby(peers) { active?.updateNearby?.(peers); }, get active() { return Boolean(active); } };
}
