export function transferring(s) {
  return Boolean(s?.folder_progress?.length || s?.handoff?.incoming_active ||
    ['preparing', 'sending', 'sent'].includes(s?.handoff?.phase));
}

export function peerStatus(peer, reconnecting) {
  if (reconnecting) return 'reconnecting';
  if (peer.connected) return 'online';
  if (peer.reachable) return 'reachable';
  if (peer.checked_at_ms) return 'offline';
  return 'unknown';
}

export function syncStatus(snapshot) {
  if (snapshot.paused || (snapshot.clipboard_paused && snapshot.files_paused)) return 'paused';
  if (snapshot.reconnecting) return 'reconnecting';
  if (!snapshot.paired.length) return 'unpaired';
  if (snapshot.paired.some(peer => peer.connected)) return snapshot.queued > 0 || transferring(snapshot) ? 'syncing' : 'ready';
  if (snapshot.paired.some(peer => peer.reachable)) return 'reachable';
  if (snapshot.paired.some(peer => !peer.checked_at_ms)) return 'unknown';
  return 'offline';
}
