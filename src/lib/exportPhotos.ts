import { startExport } from './api';
import { claimExportJob } from './exportJobs';
import { isTauri, pickFolderDialog } from './tauri';
import { notifyError } from '../store/feedback';
import { profileGeneration } from './profileCache';
import { useAppStore } from '../store/useAppStore';
import { plural } from './format';

/** Whether "Export to folder" can be offered (administrators in the desktop app). */
export const canExportToFolder = (): boolean =>
  isTauri() && useAppStore.getState().user?.role === 'admin';

/**
 * Asks for a folder and copies the originals of `assetIds` into it. The library itself is never
 * changed; progress shows in the activity panel.
 */
export async function exportPhotosToFolder(assetIds: string[], label: string): Promise<boolean> {
  if (assetIds.length === 0) return false;
  if (!isTauri()) {
    notifyError(new Error('Export to a folder is available in the desktop app.'), 'Cannot export');
    return false;
  }
  const profile = profileGeneration();
  try {
    const dest = await pickFolderDialog(`Export ${label} to…`);
    if (!dest || profile !== profileGeneration()) return false;
    const selection = [...new Set(assetIds)];
    const res = await startExport(selection, dest, true);
    if (profile !== profileGeneration()) return false;
    claimExportJob(
      res.job_id,
      `Exporting ${plural(res.total_files, 'file')} to ${dest}`,
      selection,
    );
    return true;
  } catch (err) {
    if (profile === profileGeneration()) notifyError(err, 'Could not start the export');
    return false;
  }
}
