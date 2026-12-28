import { afterEach, describe, expect, it, vi } from 'vitest';
import { getTimelineLayout } from '../src/lib/api';
import { patchTimeline, refreshTimeline, timelineIndex } from '../src/lib/timelineIndex';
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
    const {
      MAX_CACHED_LAYOUTS,
      readCachedLayout,
      writeCachedLayout,
      cachedLayoutHolds,
      cachedLayoutTag,
    } = await import('../src/lib/layoutCache');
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
    await writeCachedLayout('ok', { ...layout('ok'), cacheTag: '"5-6-7"' }, shown);
    expect(cachedLayoutTag('ok')).toBeUndefined();
    expect(cachedLayoutHolds('ok', shown)).toBe(false);
    await flush();
    expect(cachedLayoutHolds('ok', shown)).toBe(true);
    expect(cachedLayoutTag('ok')).toBe('"5-6-7"');
    expect(cachedLayoutTag('other')).toBeUndefined();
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
    expect(cachedLayoutTag('ok')).toBeUndefined();
    delete (globalThis as { indexedDB?: unknown }).indexedDB;
  });
});

describe('timeline revalidation', () => {
  const tag = '"a-1-b"';
  const updated = '"a-2-b"';
  const saved = { ...layout('old'), cacheTag: tag };
  const same = () => new Response(null, { status: 304, headers: { ETag: tag } });
  const fresh = () => Response.json(layout('new'), { headers: { ETag: updated } });
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('reuses a validated body for the exact view without a second JSON parse', async () => {
    const fetcher = vi.fn<typeof fetch>().mockResolvedValueOnce(same());
    vi.stubGlobal('fetch', fetcher);
    const index = timelineIndex(saved);
    const result = await getTimelineLayout({ folder_id: 'summer' }, undefined, {
      tag,
      data: Promise.resolve(saved),
    });
    expect(result).toBe(saved);
    expect(refreshTimeline(index, result)).toBe(index);
    expect(fetcher).toHaveBeenCalledOnce();
    const [url, options] = fetcher.mock.calls[0];
    expect(url).toContain('folder_id=summer');
    expect(new Headers(options?.headers).get('If-None-Match')).toBe(tag);
    expect(options?.cache).toBe('no-store');
  });

  it('fetches a replacement if the disk copy was evicted or another tab replaced it', async () => {
    for (const stale of [null, { ...layout('another'), cacheTag: updated }]) {
      const fetcher = vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(same())
        .mockResolvedValueOnce(fresh());
      vi.stubGlobal('fetch', fetcher);
      const result = await getTimelineLayout({}, undefined, { tag, data: Promise.resolve(stale) });
      expect(result).toEqual({ ...layout('new'), cacheTag: updated });
      expect(new Headers(fetcher.mock.calls[1][1]?.headers).has('If-None-Match')).toBe(false);
    }
  });

  it('does not wait indefinitely for storage', async () => {
    vi.useFakeTimers();
    const fetcher = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(same())
      .mockResolvedValueOnce(fresh());
    vi.stubGlobal('fetch', fetcher);
    const result = getTimelineLayout({}, undefined, { tag, data: new Promise(() => {}) });
    await vi.advanceTimersByTimeAsync(550);
    expect((await result).ids).toEqual(['new']);
  });

  it('will not retry an old account request after sign-out', async () => {
    const { clearProfileMemory } = await import('../src/lib/profileCache');
    const fetcher = vi.fn<typeof fetch>().mockResolvedValueOnce(same());
    vi.stubGlobal('fetch', fetcher);
    let finish!: (copy: null) => void;
    const result = getTimelineLayout({}, undefined, {
      tag,
      data: new Promise((resolve) => {
        finish = resolve;
      }),
    });
    await flush();
    clearProfileMemory();
    finish(null);
    await expect(result).rejects.toMatchObject({ name: 'AbortError' });
    expect(fetcher).toHaveBeenCalledOnce();
  });

  it('ignores invalid validators and never tags optimistic changes as server data', async () => {
    const fetcher = vi.fn<typeof fetch>().mockResolvedValueOnce(fresh());
    vi.stubGlobal('fetch', fetcher);
    const data = await getTimelineLayout({}, undefined, {
      tag: 'old entry',
      data: Promise.resolve(saved),
    });
    expect(new Headers(fetcher.mock.calls[0][1]?.headers).has('If-None-Match')).toBe(false);
    const index = timelineIndex(data);
    const edited = patchTimeline(index, ['new'], { is_favorite: true });
    if (edited === 'reload') throw new Error('Expected to edit the visible row');
    expect(edited.layout.cacheTag).toBeUndefined();
    expect(index.layout.cacheTag).toBe(updated);
    const revalidated = refreshTimeline(index, { ...layout('new'), cacheTag: tag });
    expect(revalidated.layout.cacheTag).toBe(tag);
    expect(revalidated.ids).toBe(index.ids);
  });
});
