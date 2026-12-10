export async function decodeImage(png) {
  const bytes = Uint8Array.from(atob(png), byte => byte.charCodeAt(0));
  return createImageBitmap(new Blob([bytes], { type: 'image/png' }));
}

export function createThumbnails(ipc, scrollRoot) {
  const cache = new Map();
  const pending = new Map();
  const visible = new Map();
  let enabled = false;
  let validIds = new Set();
  const observer = new IntersectionObserver(entries => {
    for (const entry of entries) {
      const id = entry.target.dataset.thumbnail;
      if (entry.isIntersecting) visible.set(id, entry.target);
      else if (visible.get(id) === entry.target) visible.delete(id);
    }
    loadVisible();
  }, { root: scrollRoot, rootMargin: '48px' });

  function draw(canvas, bitmap) {
    if (!bitmap || !canvas?.isConnected) return;
    const scale = Math.min(canvas.width / bitmap.width, canvas.height / bitmap.height);
    const width = bitmap.width * scale;
    const height = bitmap.height * scale;
    canvas.getContext('2d').drawImage(bitmap, (canvas.width - width) / 2, (canvas.height - height) / 2, width, height);
    canvas.classList.add('thumbnail-ready');
  }

  async function fetchImage(id) {
    try {
      const png = await ipc.invoke('get_history_image', { id, thumbnail: true });
      const bitmap = await decodeImage(png);
      if (validIds.has(id)) {
        cache.set(id, bitmap);
        draw(visible.get(id), bitmap);
      } else bitmap.close();
    } catch {
      // Keep the image-type icon. Explicit preview and copy can still retry.
      if (validIds.has(id)) cache.set(id, null);
    } finally {
      pending.delete(id);
      loadVisible();
    }
  }

  function loadVisible() {
    if (!enabled) return;
    for (const [id, canvas] of visible) {
      if (cache.has(id)) draw(canvas, cache.get(id));
      else if (pending.size < 2 && !pending.has(id)) pending.set(id, fetchImage(id));
    }
  }

  return (container, history) => {
    enabled = Boolean(container);
    observer.disconnect();
    visible.clear();
    validIds = new Set(history?.filter(entry => entry.kind === 'image').map(entry => entry.id));
    for (const [id, bitmap] of cache) {
      if (validIds.has(id)) continue;
      bitmap?.close();
      cache.delete(id);
    }
    container?.querySelectorAll('canvas[data-thumbnail]').forEach(canvas => observer.observe(canvas));
  };
}
