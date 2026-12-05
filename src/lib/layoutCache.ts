/**
 * Keeps the last timeline layout index in IndexedDB so the timeline can draw immediately on
 * the next app start, while the fresh index loads in the background (stale-while-revalidate).
 */
import type { TimelineLayoutResponse } from '../types/api';

const DB_NAME = 'truongphoto-cache';
const STORE = 'timeline-layouts';
/** Bump when the cached shape changes so old entries are ignored. */
const VERSION = 1;

/** One shared connection (opening a new one per call left them all open). */
let dbPromise: Promise<IDBDatabase | null> | null = null;

function openDb(): Promise<IDBDatabase | null> {
  dbPromise ??= openDbOnce().then((db) => {
    if (!db) dbPromise = null;
    else db.onclose = () => {
      dbPromise = null;
    };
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
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
      req.onblocked = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

/** The cached layout for `key`, or `null` (never throws). */
export async function readCachedLayout(key: string): Promise<TimelineLayoutResponse | null> {
  const db = await openDb();
  if (!db) return null;
  return new Promise((resolve) => {
    try {
      const req = db.transaction(STORE, 'readonly').objectStore(STORE).get(key);
      req.onsuccess = () => {
        const value = req.result as TimelineLayoutResponse | undefined;
        resolve(value && Array.isArray(value.ids) ? value : null);
      };
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

/** Stores `layout` under `key` (best effort). */
export async function writeCachedLayout(key: string, layout: TimelineLayoutResponse): Promise<void> {
  const db = await openDb();
  if (!db) return;
  try {
    db.transaction(STORE, 'readwrite').objectStore(STORE).put(layout, key);
  } catch {
    // Storage full or unavailable: the timeline simply loads from the server next time.
  }
}

/** Forgets every cached layout (on sign-out). */
export async function clearCachedLayouts(): Promise<void> {
  const db = await openDb();
  if (!db) return;
  try {
    db.transaction(STORE, 'readwrite').objectStore(STORE).clear();
  } catch {
    // Nothing to clear.
  }
}
