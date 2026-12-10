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
