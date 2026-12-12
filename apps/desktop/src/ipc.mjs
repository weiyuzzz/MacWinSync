// Native transport only. Browser fixtures are injected by tooling outside frontendDist.
export function connectIpc(tauri) {
  return {
    invoke(command, args) {
      if (!tauri?.core) return Promise.reject(new Error('Tauri IPC unavailable'));
      return tauri.core.invoke(command, args);
    },
    async listen(event, handler) {
      if (tauri?.event) return tauri.event.listen(event, handler);
    },
  };
}
