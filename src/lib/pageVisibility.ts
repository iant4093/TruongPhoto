// Closing to the tray can leave a Windows WebView reporting "visible".
// Keep the browser and desktop signals separate until both allow work.
let desktopHidden = false;
const desktopListeners = new Set<() => void>();

export function desktopWindowHidden(): boolean {
  return desktopHidden;
}

export function pageHidden(): boolean {
  return (
    desktopHidden ||
    (typeof document !== 'undefined' && (document.hidden || document.visibilityState === 'hidden'))
  );
}

export function setDesktopHidden(value: boolean): void {
  if (desktopHidden === value) return;
  desktopHidden = value;
  for (const refresh of desktopListeners) refresh();
}

export function observeVisibility(change: () => void): () => void {
  let previous = pageHidden();
  const refresh = () => {
    const hidden = pageHidden();
    if (previous === hidden) return;
    previous = hidden;
    change();
  };
  return observeVisibilitySignals(refresh);
}

// Media playback distinguishes a covered desktop window from one hidden to the tray.
// It needs both signals even when their combined visibility has not changed.
export function observeVisibilitySignals(refresh: () => void): () => void {
  desktopListeners.add(refresh);
  document.addEventListener('visibilitychange', refresh);
  return () => {
    desktopListeners.delete(refresh);
    document.removeEventListener('visibilitychange', refresh);
  };
}

/** Attach once per main window. A tray popover has its own document. */
export function trackDesktopVisibility(): () => void {
  let disposed = false;
  let changed = false;
  const listeners: Array<() => void> = [];
  const setHidden = (hidden: boolean) => {
    if (disposed) return;
    changed = true;
    setDesktopHidden(hidden);
  };
  const restore = () => setHidden(false);
  const hide = () => setHidden(true);
  const attach = (off: () => void) => {
    if (disposed) off();
    else listeners.push(off);
  };
  window.addEventListener('focus', restore);
  window.addEventListener('tp-window-hidden', hide);
  void import('@tauri-apps/api/window')
    .then(({ getCurrentWindow }) => {
      if (disposed) return;
      const current = getCurrentWindow();
      void current
        .listen('main-window-hidden', hide)
        .then(attach)
        .catch(() => {});
      void current
        .listen('main-window-shown', restore)
        .then(attach)
        .catch(() => {});
      // An app started at login may already be hidden when React mounts.
      void current
        .isVisible()
        .then((visible) => {
          if (!changed && visible === false) hide();
        })
        .catch(() => {});
    })
    .catch(() => {});
  return () => {
    disposed = true;
    for (const off of listeners) off();
    window.removeEventListener('focus', restore);
    window.removeEventListener('tp-window-hidden', hide);
    setDesktopHidden(false);
  };
}
