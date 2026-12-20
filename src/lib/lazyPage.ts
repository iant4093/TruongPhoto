import { createElement, lazy, useState, type ComponentType } from 'react';

const RELOAD_KEY = 'tp.pageReloadAt';
/** Fallback for this page load when session storage can't be used. */
let reloadedAtFallback = 0;

/** A lazily loaded page that can also be fetched ahead of time with `preload()`. */
export type LazyPage<T extends ComponentType<object>> = ComponentType<React.ComponentProps<T>> & {
  preload: () => Promise<void>;
};

/**
 * `React.lazy` for app pages that survives app updates: a page left open across an update asks
 * for code files that no longer exist, so the first failed load reloads the page (picking up
 * the new files) and only a repeated failure is surfaced to the error boundary.
 *
 * Once `preload()` has fetched the page, opening it renders straight away instead of flashing
 * a "Loading…" placeholder first.
 */
export function lazyPage<T extends ComponentType<object>>(
  load: () => Promise<{ default: T }>,
): LazyPage<T> {
  let loaded: T | null = null;
  let pending: Promise<{ default: T }> | null = null;
  const loadOnce = () => {
    pending ??= load().then(
      (module) => {
        loaded = module.default;
        return module;
      },
      (err) => {
        pending = null;
        throw err;
      },
    );
    return pending;
  };

  const Lazy = lazy(async () => {
    try {
      return await loadOnce();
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

  const Page = (props: React.ComponentProps<T>) => {
    // Chosen once per mount, so a page that started through `Lazy` is never swapped (and
    // remounted) when its code finishes loading in the background.
    const [Ready] = useState(() => loaded);
    return createElement((Ready ?? Lazy) as ComponentType<React.ComponentProps<T>>, props);
  };
  Page.preload = () =>
    loadOnce().then(
      () => undefined,
      () => undefined,
    );
  return Page as LazyPage<T>;
}
