import { setAssetFavorite, setAssetsFavorite } from './api';
import { publishAssetPatch, publishFavoriteBatch } from './assetPatches';
import { onProfileReset, profileGeneration } from './profileCache';
import { notifyError } from '../store/feedback';

// Taps on different photos can save concurrently. A selection takes one
// place in each affected photo's queue with one shared completion promise.
// A tap during the batch stays optimistic and is applied last.
type Tap = { done: Promise<void>; desired: boolean; confirmed: boolean };
type Save = Tap | { done: Promise<void> };
const pending = new Map<string, Save>();
// Several phones can edit the same library. Coalesce nearby changes into
// one patch per state, and never interrupt a tap or batch still being saved.
const received = new Map<string, boolean>();
let flushTimer: ReturnType<typeof setTimeout> | undefined;
onProfileReset(() => {
  pending.clear();
  received.clear();
  clearTimeout(flushTimer);
  flushTimer = undefined;
});

function flushLiveFavorites() {
  clearTimeout(flushTimer);
  flushTimer = undefined;
  const starred: string[] = [];
  const removed: string[] = [];
  for (const [id, favorite] of received) {
    if (pending.has(id)) continue;
    received.delete(id);
    (favorite ? starred : removed).push(id);
  }
  if (starred.length) publishFavoriteBatch(starred, true);
  if (removed.length) publishFavoriteBatch(removed, false);
}

function scheduleLiveFavorites() {
  if (received.size && !flushTimer) flushTimer = setTimeout(flushLiveFavorites, 80);
}

export function receiveLiveFavorites(ids: string[], favorite: boolean) {
  for (const id of ids) received.set(id, favorite);
  // A hidden tab may suspend its timers. Bound changes waiting for paint.
  if (received.size >= 2000) flushLiveFavorites();
  else scheduleLiveFavorites();
}

function completion() {
  let finish!: () => void;
  const done = new Promise<void>((resolve) => {
    finish = resolve;
  });
  return { done, finish };
}

function pendingTap(id: string) {
  const save = pending.get(id);
  return save && 'desired' in save ? save : undefined;
}

export const pendingFavorite = (id: string) => pendingTap(id)?.desired;

// A later tap owns the visible star. Keep its rollback point current
// without briefly replacing the optimistic change with an older response.
function canPublish(id: string, save: Save, confirmed: boolean) {
  // A confirmation may reach the socket before the HTTP response.
  if (received.get(id) === confirmed) received.delete(id);
  const next = pendingTap(id);
  if (!next || next === save) return true;
  next.confirmed = confirmed;
  return false;
}

export async function togglePhotoFavorite(id: string, current: boolean): Promise<void> {
  const active = pendingTap(id);
  if (active) {
    active.desired = !active.desired;
    publishAssetPatch(id, { is_favorite: active.desired }, true);
    return;
  }
  const before = pending.get(id);
  const generation = profileGeneration();
  const { done, finish } = completion();
  const edit: Tap = { desired: !current, confirmed: current, done };
  pending.set(id, edit);
  try {
    publishAssetPatch(id, { is_favorite: edit.desired }, true);
    if (before) await before.done;
    while (generation === profileGeneration()) {
      const saving = edit.desired;
      try {
        await setAssetFavorite(id, saving);
        if (generation !== profileGeneration()) return;
        edit.confirmed = saving;
        // A follow-up tap supersedes this receipt even before its own save returns.
        if (received.get(id) === saving) received.delete(id);
      } catch (error) {
        if (generation !== profileGeneration()) return;
        if (saving !== edit.desired) continue;
        notifyError(error, 'Could not update favorite');
      }
      if (generation !== profileGeneration()) return;
      if (saving !== edit.desired) continue;
      if (canPublish(id, edit, edit.confirmed)) {
        publishAssetPatch(id, { is_favorite: edit.confirmed });
      }
      return;
    }
  } finally {
    if (pending.get(id) === edit) pending.delete(id);
    finish();
    scheduleLiveFavorites();
  }
}

export async function saveFavoriteSelection(
  ids: string[],
  favorite: boolean,
  onProgress?: (n: number) => void,
) {
  const generation = profileGeneration();
  const { done, finish } = completion();
  const save = { done };
  const earlier = new Set<Promise<void>>();
  for (const id of ids) {
    const previous = pending.get(id);
    if (previous && previous !== save) earlier.add(previous.done);
    pending.set(id, save);
  }
  try {
    if (earlier.size) await Promise.all(earlier);
    if (generation !== profileGeneration()) throw new DOMException('Profile changed', 'AbortError');
    const result = await setAssetsFavorite(ids, favorite, onProgress);
    if (generation === profileGeneration()) {
      const visible = result.confirmed.filter((id) => canPublish(id, save, favorite));
      if (visible.length) publishFavoriteBatch(visible, favorite);
    }
    return result;
  } finally {
    for (const id of ids) if (pending.get(id) === save) pending.delete(id);
    finish();
    scheduleLiveFavorites();
  }
}
