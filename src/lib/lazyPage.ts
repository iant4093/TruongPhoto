import { lazy, type ComponentType } from 'react';

const RELOAD_KEY = 'tp.pageReloadAt';
/** Fallback for this page load when session storage can't be used. */
let reloadedAtFallback = 0;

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
      let last = reloadedAtFallback;
      let canRemember = true;
      try {
        last = Math.max(last, Number(sessionStorage.getItem(RELOAD_KEY) ?? 0));
        sessionStorage.setItem(RELOAD_KEY, String(Date.now()));
      } catch {
        // Without storage a reload can't tell it already happened, which could reload
        // forever: show the error (with its Reload button) instead.
        canRemember = false;
      }
      reloadedAtFallback = Date.now();
      if (canRemember && typeof window !== 'undefined' && Date.now() - last > 30_000) {
        window.location.reload();
        return new Promise<{ default: T }>(() => {});
      }
      throw err;
    }
  });
}
