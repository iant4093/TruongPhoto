import type { AssetSummary } from '../types/api';

type AssetPatchListener = (assetId: string, patch: Partial<AssetSummary>) => void;

const listeners = new Set<AssetPatchListener>();

/**
 * Lets the viewer and the details panel update one photo's tile in whichever grid is showing it
 * (a favourite, a new title) without reloading the whole library.
 */
export function subscribeAssetPatches(listener: AssetPatchListener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function publishAssetPatch(assetId: string, patch: Partial<AssetSummary>): void {
  for (const listener of Array.from(listeners)) listener(assetId, patch);
}

/** Returns whether the viewer was opened from this listener's grid. */
type AssetsTrashedListener = (assetIds: string[]) => boolean;

const trashedListeners = new Set<AssetsTrashedListener>();

/**
 * Lets the viewer remove trashed photos from whichever grid is showing them without reloading
 * the whole library.
 */
export function subscribeAssetsTrashed(listener: AssetsTrashedListener): () => void {
  trashedListeners.add(listener);
  return () => {
    trashedListeners.delete(listener);
  };
}

/**
 * Tells the grids that photos were trashed. Returns whether the grid the viewer was opened from
 * took them out; when not (search results, strips, other lists), the caller reloads instead.
 */
export function publishAssetsTrashed(assetIds: string[]): boolean {
  let handled = false;
  for (const listener of Array.from(trashedListeners)) {
    if (listener(assetIds)) handled = true;
  }
  return handled;
}

/** A photo a favourites-only list dropped when it was unfavourited, and where it stood. */
export interface DroppedFavorite {
  asset: AssetSummary;
  index: number;
}

/**
 * Applies a viewer patch to a favourites-only list: an unfavourited photo leaves the list (and is
 * remembered in `dropped`), and favouriting it again puts it back where it was. Returns the new
 * list and how the total count changes, or `'reload'` when a photo not in the list became a
 * favourite and its place is unknown.
 */
export function patchFavoritesList(
  items: AssetSummary[],
  dropped: Map<string, DroppedFavorite>,
  assetId: string,
  patch: Partial<AssetSummary>,
): { items: AssetSummary[]; countDelta: number } | 'reload' {
  const index = items.findIndex((a) => a.id === assetId);
  if (index >= 0) {
    if (patch.is_favorite === false) {
      dropped.set(assetId, { asset: items[index], index });
      return { items: items.filter((a) => a.id !== assetId), countDelta: -1 };
    }
    return {
      items: items.map((a) => (a.id === assetId ? { ...a, ...patch } : a)),
      countDelta: 0,
    };
  }
  if (patch.is_favorite !== true) return { items, countDelta: 0 };
  const back = dropped.get(assetId);
  if (!back) return 'reload';
  dropped.delete(assetId);
  const next = items.slice();
  next.splice(Math.min(back.index, next.length), 0, { ...back.asset, ...patch });
  return { items: next, countDelta: 1 };
}
