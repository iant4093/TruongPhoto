import { restoreTrashAssets, type TrashResult } from './api';
import { notifyError, notifySuccess, notifyInfo } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import { profileGeneration } from './profileCache';

/** Only selected tiles count. The server can also return hidden stack members. */
export function trashedTiles(result: TrashResult, selected: string[]) {
  if (!result.receipts?.length)
    return !result.incomplete && result.trashed_count >= selected.length ? selected : [];
  const changed = new Set(result.receipts.flatMap((part) => part.trashed_ids));
  return selected.filter((id) => changed.has(id));
}

export function notifyTrashed(result: TrashResult, message: string, refresh?: () => Promise<void>) {
  if (!result.trashed_count) {
    notifyInfo('No items moved. The selection may have changed.');
    return;
  }
  const generation = profileGeneration();
  const receipts = result.receipts;
  const undo = async () => {
    if (generation !== profileGeneration()) return;
    let restored = 0;
    try {
      for (const part of receipts ?? []) {
        if (generation !== profileGeneration()) return;
        restored += (await restoreTrashAssets(part.trashed_ids, part.deleted_at_ms)).restored_count;
      }
      if (generation !== profileGeneration()) return;
      if (restored === result.trashed_count) notifySuccess('Restored from Trash');
      else notifyInfo(`Restored ${restored} of ${result.trashed_count}. Other items have changed.`);
    } catch (error) {
      notifyError(error, 'Could not restore all photos');
    } finally {
      if (generation === profileGeneration()) {
        useAppStore.getState().bumpLibraryRevision();
        await refresh?.();
      }
    }
  };
  const action = receipts?.length ? undo : undefined;
  if (result.incomplete)
    notifyInfo(`${message}. The rest could not be confirmed. Check Trash before retrying.`, action);
  else notifySuccess(message, action);
}
