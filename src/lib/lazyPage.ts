import { lazy, type ComponentType } from 'react';

const RELOAD_KEY = 'tp.pageReloadAt';

/**
 * `React.lazy` for app pages that survives app updates: a page left open across an update asks
 * for code files that no longer exist, so the first failed load reloads the page (picking up
 * the new files) and only a repeated failure is surfaced to the error boundary.
 */
export function lazyPage<T extends ComponentType<object>>(load: () => Promise<{ default: T }>) {
  return lazy(async () => {
    try {
      return await load();
    } catch (err) {
      let last = 0;
      try {
        last = Number(sessionStorage.getItem(RELOAD_KEY) ?? 0);
      } catch {
        // Storage unavailable: fall through to the error boundary.
      }
      if (typeof window !== 'undefined' && Date.now() - last > 30_000) {
        try {
          sessionStorage.setItem(RELOAD_KEY, String(Date.now()));
        } catch {
          // Ignore.
        }
        window.location.reload();
        return new Promise<{ default: T }>(() => {});
      }
      throw err;
    }
  });
}
