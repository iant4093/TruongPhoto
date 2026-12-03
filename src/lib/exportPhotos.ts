import { startExport } from './api';
import { isTauri, pickFolderDialog } from './tauri';
import { notifyError, notifySuccess } from '../store/feedback';
import { plural } from './format';

/** Whether "Export to folder" can be offered (desktop app on this computer). */
export const canExportToFolder = (): boolean => isTauri();

/**
 * Asks for a folder and copies the originals of `assetIds` into it. The library itself is never
 * changed; progress shows in the activity panel.
 */
export async function exportPhotosToFolder(assetIds: string[], label: string): Promise<void> {
  if (assetIds.length === 0) return;
  if (!isTauri()) {
    notifyError(new Error('Export to a folder is available in the desktop app.'), 'Cannot export');
    return;
  }
  const dest = await pickFolderDialog(`Export ${label} to…`);
  if (!dest) return;
  try {
    const res = await startExport(assetIds, dest, true);
    notifySuccess(`Exporting ${plural(res.total_files, 'file')} to ${dest}`);
  } catch (err) {
    notifyError(err, 'Could not start the export');
  }
}
