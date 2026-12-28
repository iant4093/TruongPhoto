/**
 * Keeps the last timeline layout index in IndexedDB so the timeline can draw immediately on
 * the next app start, while the fresh index loads in the background (stale-while-revalidate).
 */
import { validLayout } from './timelineIndex';
import { onProfileReset, profileGeneration } from './profileCache';
import type { TimelineLayoutResponse } from '../types/api';

const DB_NAME = 'truongphoto-cache';
const STORE = 'timeline-layouts';
/** Bump when the cached shape changes so old entries are ignored. */
const VERSION = 1;

/**
 * The tiles last drawn from or written to the cache, and under which key, so a refresh that
 * changed nothing (including coming back to the view) writes nothing.
 */
let lastStored: { key: string; shown: WeakRef<object>; tag?: string } | null = null;

onProfileReset(() => {
  lastStored = null;
});

/** This hint outlives the grid, but does not keep any photos in memory. */
export function cachedLayoutTag(key: string): string | undefined {
  return lastStored?.key === key ? lastStored.tag : undefined;
}

/** Records that the layout cached under `key` is exactly what `shown` holds. */
export function noteCachedLayout(key: string, shown: unknown, tag?: string): void {
  lastStored =
    typeof WeakRef !== 'undefined' && typeof shown === 'object' && shown !== null
      ? { key, shown: new WeakRef(shown), tag }
      : null;
}

/** Whether the layout cached under `key` is already exactly what `shown` holds. */
export function cachedLayoutHolds(key: string, shown: unknown): boolean {
  return lastStored !== null && lastStored.key === key && lastStored.shown.deref() === shown;
}

/** One shared connection (opening a new one per call left them all open). */
let dbPromise: Promise<IDBDatabase | null> | null = null;

function openDb(): Promise<IDBDatabase | null> {
  dbPromise ??= openDbOnce().then((db) => {
    if (!db) dbPromise = null;
    else {
      db.onclose = () => {
        dbPromise = null;
      };
      db.onversionchange = () => {
        db.close();
        dbPromise = null;
      };
    }
    return db;
  });
  return dbPromise;
}

function openDbOnce(): Promise<IDBDatabase | null> {
  if (typeof indexedDB === 'undefined') return Promise.resolve(null);
  return new Promise((resolve) => {
    try {
      const req = indexedDB.open(DB_NAME, VERSION);
      req.onupgradeneeded = () => {
        if (!req.result.objectStoreNames.contains(STORE)) req.result.createObjectStore(STORE);
      };
      let blocked = false;
      req.onsuccess = () => {
        if (blocked) req.result.close();
        else resolve(req.result);
      };
      req.onerror = () => resolve(null);
      req.onblocked = () => {
        blocked = true;
        resolve(null);
      };
    } catch {
      resolve(null);
    }
  });
}

/** How many layouts (one per filter combination) are kept; older ones are deleted. */
export const MAX_CACHED_LAYOUTS = 3;
/** Entry holding the cached keys, most recently used first. */
const RECENT_KEY = '__recent__';

/** Moves `key` to the front of the recently used list and deletes layouts that fell off it. */
function touch(store: IDBObjectStore, key: string): void {
  const recentReq = store.get(RECENT_KEY);
  recentReq.onsuccess = () => {
    const prev = Array.isArray(recentReq.result) ? (recentReq.result as string[]) : [];
    const recent = [key, ...prev.filter((k) => k !== key)].slice(0, MAX_CACHED_LAYOUTS);
    if (recent.length !== prev.length || recent.some((k, i) => k !== prev[i])) {
      store.put(recent, RECENT_KEY);
    }
    // Also drops layouts cached before the list existed.
    const keysReq = store.getAllKeys();
    keysReq.onsuccess = () => {
      const keep = new Set<IDBValidKey>([RECENT_KEY, ...recent]);
      for (const k of keysReq.result) {
        if (!keep.has(k)) store.delete(k);
      }
    };
  };
}

/** The cached layout for `key`, or `null` (never throws). */
export async function readCachedLayout(
  key: string,
  signal?: AbortSignal,
): Promise<TimelineLayoutResponse | null> {
  const generation = profileGeneration();
  const stale = () => signal?.aborted || generation !== profileGeneration();
  const db = await openDb();
  if (!db || stale()) return null;
  return new Promise((resolve) => {
    try {
      const tx = db.transaction(STORE, 'readwrite');
      tx.onabort = () => resolve(null);
      const store = tx.objectStore(STORE);
      const req = store.get(key);
      req.onsuccess = () => {
        if (stale()) return resolve(null);
        const value = req.result as TimelineLayoutResponse | undefined;
        const found = validLayout(value) ? value : null;
        try {
          if (found) touch(store, key);
          else if (value !== undefined) store.delete(key);
        } catch {
          // Recency and eviction are best effort.
        }
        resolve(found);
      };
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

/**
 * Stores `layout` under `key` (best effort), keeping only the {@link MAX_CACHED_LAYOUTS} most
 * recently used layouts. `shown` is what the layout was taken from, when it is exactly that.
 */
export async function writeCachedLayout(
  key: string,
  layout: TimelineLayoutResponse,
  shown?: unknown,
): Promise<void> {
  const generation = profileGeneration();
  const db = await openDb();
  if (!db || generation !== profileGeneration()) return;
  try {
    const tx = db.transaction(STORE, 'readwrite');
    // A successful put may still be rolled back on quota or I/O errors.
    tx.oncomplete = () => {
      if (generation === profileGeneration()) noteCachedLayout(key, shown, layout.cacheTag);
    };
    const store = tx.objectStore(STORE);
    store.put(layout, key);
    touch(store, key);
  } catch {
    // Storage full or unavailable: the timeline simply loads from the server next time.
  }
}

/** Forgets every cached layout (on sign-out). */
export async function clearCachedLayouts(): Promise<void> {
  lastStored = null;
  const db = await openDb();
  if (!db) return;
  try {
    db.transaction(STORE, 'readwrite').objectStore(STORE).clear();
  } catch {
    // Nothing to clear.
  }
}
