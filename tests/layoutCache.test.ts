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
    transaction: () => ({ objectStore: () => store }),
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
    const { MAX_CACHED_LAYOUTS, readCachedLayout, writeCachedLayout } = await import(
      '../src/lib/layoutCache'
    );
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
    delete (globalThis as { indexedDB?: unknown }).indexedDB;
  });
});
