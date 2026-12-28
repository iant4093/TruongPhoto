import { describe, expect, it } from 'vitest';
import type { TimelineLayoutResponse } from '../src/types/api';

/** Just enough of IndexedDB for the layout cache: one store, async requests. */
function fakeIndexedDb() {
  const data = new Map<IDBValidKey, unknown>();
  const request = <T>(run: () => T) => {
    const req: { result?: T; onsuccess?: () => void; onerror?: () => void } = {};
    queueMicrotask(() => {
      req.result = run();
      req.onsuccess?.();
    });
    return req;
  };
  const store = {
    get: (key: IDBValidKey) => request(() => data.get(key)),
    put: (value: unknown, key: IDBValidKey) => request(() => void data.set(key, value)),
    delete: (key: IDBValidKey) => request(() => void data.delete(key)),
    getAllKeys: () => request(() => Array.from(data.keys())),
    clear: () => request(() => data.clear()),
  };
  const db = {
    objectStoreNames: { contains: () => true },
    transaction: () => {
      const tx = { objectStore: () => store, oncomplete: null as null | (() => void) };
      setTimeout(() => tx.oncomplete?.(), 0);
      return tx;
    },
    onclose: null,
  };
  const factory = { open: () => request(() => db) };
  return { factory, data };
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

const layout = (id: string): TimelineLayoutResponse => ({
  total_count: 1,
  ids: [id],
  capture_at_ms: [1],
  aspect_ratios: [1],
  kinds: [0],
  kind_names: ['photo'],
  flags: [0],
  stack_counts: [1],
  durations_ms: {},
  titles: {},
});

describe('layout cache', () => {
  it('keeps only the most recently used layouts', async () => {
    const { factory, data } = fakeIndexedDb();
    (globalThis as { indexedDB?: unknown }).indexedDB = factory;
    const { MAX_CACHED_LAYOUTS, readCachedLayout, writeCachedLayout, cachedLayoutHolds } =
      await import('../src/lib/layoutCache');
    // A layout cached before the limit existed is dropped too.
    data.set('old|{}', layout('old'));
    for (const key of ['a', 'b', 'c']) {
      await writeCachedLayout(key, layout(key));
      await flush();
    }
    // Reading "a" makes it recent again, so "b" is the one that goes.
    expect((await readCachedLayout('a'))?.ids).toEqual(['a']);
    await flush();
    await writeCachedLayout('d', layout('d'));
    await flush();

    const layouts = Array.from(data.keys()).filter((k) => k !== '__recent__');
    expect(layouts.sort()).toEqual(['a', 'c', 'd']);
    expect(layouts).toHaveLength(MAX_CACHED_LAYOUTS);
    expect(await readCachedLayout('b')).toBeNull();
    for (const invalid of [
      { ids: ['a'] },
      { ...layout('old'), flags: [] },
      { ...layout('old'), titles: { 0: { invalid: true } } },
      { ...layout('old'), placeholder_hashes: [42] },
      { ...layout('old'), kinds: [17] },
    ]) {
      data.set('damaged', invalid);
      expect(await readCachedLayout('damaged')).toBeNull();
      await flush();
      expect(data.has('damaged')).toBe(false);
    }
    const shown = {};
    await writeCachedLayout('ok', layout('ok'), shown);
    expect(cachedLayoutHolds('ok', shown)).toBe(false);
    await flush();
    expect(cachedLayoutHolds('ok', shown)).toBe(true);
    const cancelled = new AbortController();
    const stale = readCachedLayout('ok', cancelled.signal);
    cancelled.abort();
    expect(await stale).toBeNull();
    const nextProfile = {};
    await writeCachedLayout('old-profile', layout('old-profile'), nextProfile);
    const { clearProfileMemory } = await import('../src/lib/profileCache');
    clearProfileMemory();
    await flush();
    expect(cachedLayoutHolds('old-profile', nextProfile)).toBe(false);
    delete (globalThis as { indexedDB?: unknown }).indexedDB;
  });
});
