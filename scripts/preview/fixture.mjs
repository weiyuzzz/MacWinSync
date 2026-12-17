// Playwright init script. Kept outside Tauri's frontendDist.
export function installPreview(scenario = 'connected') {
  if (typeof location !== 'undefined') scenario = new URLSearchParams(location.search).get('fixture') ?? scenario;
  const now = Date.now();
  const peers = [
    { id: 'studio-win', handoff_capable: true, name: 'Studio PC', connected: true, reachable: true, addresses: ['192.168.1.42'],
      fingerprint: '8b'.repeat(32), live_sockets: 1, last_seen_ms: now - 5000, checked_at_ms: now - 3500,
      last_sync_ms: now - 59000, last_sync_kind: 'sent', clipboard_wait_ms: 14 },
    { id: 'travel-pc', name: 'Travel laptop', connected: false, reachable: false, addresses: ['192.168.1.19'],
      fingerprint: '3c'.repeat(32), live_sockets: 0, last_seen_ms: now - 3600000, checked_at_ms: now - 3500,
      last_sync_ms: now - 3600000, last_sync_kind: 'received' },
  ];
  const nearby = [{ id: 'workstation', name: 'Office workstation', addresses: ['192.168.1.64'] }];
  if (scenario === 'offline') {
    for (const peer of peers) Object.assign(peer, { connected: false, reachable: false, live_sockets: 0 });
  }
  const exampleLogs = [
    { ts_ms: now - 155000, level: 'info', message: 'paired with Studio PC (studio-win)' },
    { ts_ms: now - 98000, level: 'debug', message: 'discovered peer workstation (Office workstation) at 192.168.1.64' },
    { ts_ms: now - 78000, level: 'info', message: 'probe Studio PC: reachable' },
    { ts_ms: now - 52000, level: 'warn', message: 'probe Travel laptop: offline' },
    { ts_ms: now - 15000, level: 'info', message: 'peer confirmed save of notes/project-plan.txt' },
  ];
  const history = [
    { id: 'text-1', preview: 'Release checklist — verify both installers', ts_ms: now - 60000, kind: 'text', size_kb: 1, source: 'local' },
    { id: 'text-2', preview: 'https://github.com/weiyuzzz/MacWinSync', ts_ms: now - 3600000, kind: 'text', size_kb: 1, source: 'remote' },
    { id: 'image-1', preview: 'Image · 240×140', ts_ms: now - 4000000, kind: 'image', size_kb: 12, source: 'local' },
    { id: 'text-3', preview: 'Meeting notes: move test assets to the shared folder', ts_ms: now - 92000000, kind: 'text', size_kb: 1, source: 'remote' },
  ];
  let mappings = [];
  const status = {
    cli_enabled: false,
    device_name: scenario === 'windows' ? 'Studio PC' : 'MacBook Pro',
    platform: scenario === 'windows' ? 'windows' : 'macos', version: '0.5.0', device_id: 'local-device',
    sync_folder: scenario === 'windows' ? 'C:\\Users\\Alex\\MacWinSync' : '/Users/alex/MacWinSync', local_addresses: ['192.168.1.11'], discovered: nearby,
    handoff: { peer: '', automatic: false, phase: '', items: [], done: 0, received: '', error: '' },
    discovery_available: true, clipboard_paused: false, files_paused: false, oversized_image_ms: scenario === 'oversized' ? now : 0,
    paired: scenario === 'first-run' ? [] : peers, paused: false,
    reconnecting: scenario === 'reconnecting', queued: scenario === 'transferring' ? 2 : 0,
    connections: scenario === 'connected' ? 1 : 0, last_sync_ms: scenario === 'first-run' ? 0 : now - 59000,
    last_sync_kind: 'sent', file_count: scenario === 'first-run' ? 0 : 18, files_synced: 9,
    files_sent: 6, files_saved: 5, conflict_count: 0, latest_conflict: null, clipboard_dropped: 0,
    auto_start: true, history_paused: false, history_filter_secrets: true, history_secret_dropped: 0,
    offline_clipboard_recovery: true, pending_filter_secrets: true, history_retention_hours: 72,
    log_file_enabled: true, pairing_seconds_left: 0,
  };
  const calls = [];
  const handlers = new Map();
  let error;
  let clipped = scenario === 'first-run' ? [] : history;
  let events = exampleLogs;
  let code = '';
  let expiry = 0;
  async function invoke(command, args = {}) {
    calls.push([command, args]);
    if (error?.command === command) {
      const reason = error.reason;
      if (!error.keep) error = undefined;
      throw new Error(reason);
    }
    switch (command) {
      case 'get_status':
        if (scenario === 'unavailable') throw new Error('Backend unavailable');
        status.pairing_seconds_left = Math.max(0, Math.ceil((expiry - Date.now()) / 1000));
        return structuredClone(status);
      case 'get_mappings': return structuredClone(mappings);
      case 'save_mappings': mappings = structuredClone(args.maps); return;
      case 'read_path':
        if (!mappings.length) throw new Error('No matching path mapping');
        return mappings[0].mac + '/设计 稿.png';
      case 'set_cli_enabled': status.cli_enabled = args.enabled; return;
      case 'get_history': return structuredClone(clipped);
      case 'get_logs': return structuredClone(events);
      case 'get_log_path': return '/Users/alex/Library/Logs/MacWinSync/macwinsync.log';
      case 'get_sync_folder_health': return 'readable';

      case 'get_own_fingerprint': return '2d'.repeat(32);
      case 'allow_pairing': code = '042691'; expiry = Date.now() + 60000; return code;
      case 'show_pairing_code': return expiry > Date.now() ? code : '';
      case 'cancel_pairing': code = ''; expiry = 0; return;
      case 'request_pairing':
        if (args.code !== '042691') return { accepted: false };
        status.paired.push({ ...peers[0], id: nearby[0].id, name: nearby[0].name });
        status.discovered = [];
        return { accepted: true, fingerprint: 'a3'.repeat(32) };
      case 'configure_handoff': Object.assign(status.handoff, args, { items: [], phase: '', done: 0 }); return;
      case 'send_handoff': Object.assign(status.handoff, { phase: 'sending', done: 6 * 1048576,
        items: [{ name: 'Design.png', directory: false, size: 4 * 1048576 }, { name: 'Walkthrough.mp4', directory: false, size: 8 * 1048576 }] }); return;
      case 'open_inbox': return;
      case 'cancel_handoff': status.handoff.phase = 'cancelled'; return;
      case 'set_channel_paused': status[args.channel + '_paused'] = args.paused; return;
      case 'set_paused': status.paused = args.paused; return;
      case 'set_auto_start': status.auto_start = args.enabled; return args.enabled;
      case 'set_history_paused': status.history_paused = args.paused; return args.paused;
      case 'set_history_filter_secrets': status.history_filter_secrets = args.enabled; return args.enabled;
      case 'set_offline_clipboard_recovery': status.offline_clipboard_recovery = args.enabled; return args.enabled;
      case 'set_pending_filter_secrets': status.pending_filter_secrets = args.enabled; return args.enabled;
      case 'set_history_retention_hours': status.history_retention_hours = args.hours; return args.hours;
      case 'clear_history': clipped = []; return;
      case 'clear_logs': events = []; return;
      case 'apply_history':
      case 'copy_technical_text': return;
      case 'get_history_image': {
        const canvas = document.createElement('canvas');
        canvas.width = 240;
        canvas.height = 140;
        const ctx = canvas.getContext('2d');
        ctx.fillStyle = '#305fa8';
        ctx.fillRect(0, 0, 240, 140);
        ctx.fillStyle = '#fff';
        ctx.fillRect(35, 45, 170, 50);
        return canvas.toDataURL().split(',')[1];
      }
      case 'remove_peer': status.paired = status.paired.filter(peer => peer.id !== args.id); return;
      case 'set_sync_folder': status.sync_folder = args.path; return args.path;
      case 'pick_sync_folder': status.sync_folder = '/Users/alex/Shared'; return status.sync_folder;
      case 'open_sync_folder':
      case 'open_log_contents':
      case 'open_log_file':
      case 'open_project_site':
      case 'refresh_peer_status': return;
      default: throw new Error('Unexpected preview command ' + command);
    }
  }
  window.__TAURI_INTERNALS__ = { invoke };
  window.__TAURI__ = { core: { invoke }, event: {
    async listen(event, handler) { handlers.set(event, handler); return () => handlers.delete(event); },
  } };
  window.preview = { calls, status,
    expire() { expiry = 0; },
    fail(command, reason, keep = false) { error = { command, reason, keep }; },
    emit(event) { handlers.get(event)?.({}); },
  };
}
