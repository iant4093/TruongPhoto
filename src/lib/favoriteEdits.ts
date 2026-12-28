import { setAssetFavorite } from './api';
import { publishAssetPatch } from './assetPatches';
import { onProfileReset } from './profileCache';
import { notifyError } from '../store/feedback';

// A photo can be starred in the grid, opened and changed again while a slow
// server is still saving the first tap. Keep at most one write per photo in flight.
const pending = new Map<string, { desired: boolean; confirmed: boolean }>();
onProfileReset(() => pending.clear());

export const pendingFavorite = (id: string) => pending.get(id)?.desired;

export async function togglePhotoFavorite(id: string, current: boolean): Promise<void> {
  const active = pending.get(id);
  const edit = active ?? { desired: current, confirmed: current };
  edit.desired = !edit.desired;
  pending.set(id, edit);
  publishAssetPatch(id, { is_favorite: edit.desired }, true);
  if (active) return;

  while (pending.get(id) === edit) {
    const saving = edit.desired;
    try {
      await setAssetFavorite(id, saving);
      edit.confirmed = saving;
    } catch (error) {
      if (pending.get(id) !== edit) return;
      // A newer tap supersedes this failure. Send the last requested value
      // even if the network dropped the previous confirmation.
      if (saving !== edit.desired) continue;
      notifyError(error, 'Could not update favorite');
    }
    if (pending.get(id) !== edit) return;
    if (saving !== edit.desired) continue;
    pending.delete(id);
    publishAssetPatch(id, { is_favorite: edit.confirmed });
  }
}
