// Independent from the one-second sync status poll and from sync settings.
export function createUpdates(ipc, render) {
  const state = { phase: 'idle' };
  const busy = () => ['checking', 'downloading', 'installing'].includes(state.phase);
  function change(phase, fields = {}) {
    Object.assign(state, { phase, error: null, percent: null }, fields);
    render();
  }

  async function check() {
    if (busy()) return;
    const origin = document.activeElement;
    change('checking', { version: null });
    try {
      const version = await ipc.invoke('check_update');
      change(version ? 'available' : 'current', { version });
    } catch (error) {
      change('failed', { error: String(error) });
    }
    if (origin?.dataset.focus === 'update' && document.activeElement === document.body) {
      document.querySelector('[data-focus="update"]')?.focus({ preventScroll: true });
    }
  }

  async function install() {
    if (state.phase !== 'available') return;
    change('downloading');
    let unlisten;
    try {
      unlisten = await ipc.listen('macwinsync:update-progress', ({ payload }) => {
        if (state.phase !== 'downloading') return;
        if (payload === 'installing') change('installing');
        else if (Number.isInteger(payload)) change('downloading', { percent: payload });
      });
      await ipc.invoke('install_update', { version: state.version });
      change('installing');
    } catch (error) {
      change('failed', { error: String(error), version: null });
    } finally {
      unlisten?.();
    }
  }
  return { state, busy, check, install };
}
