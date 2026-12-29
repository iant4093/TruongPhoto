import { notifyError, notifyInfo, notifySuccess, useFeedback } from '../store/feedback';
import { onProfileReset } from './profileCache';

/** How an export ended, as reported by its last progress event. */
export interface ExportResult {
  status: string;
  processed: number;
  message?: string | null;
}

/** Ids of exports started from this window, so only it announces when they finish. */
const ownJobs = new Map<number, number>();
/** Exports that finished before this window learned their id (tiny exports can be that fast). */
const unclaimed = new Map<number, ExportResult>();

onProfileReset(() => {
  for (const toastId of ownJobs.values()) useFeedback.getState().dismiss(toastId);
  ownJobs.clear();
  unclaimed.clear();
});

function announce(result: ExportResult): void {
  if (result.status === 'completed' && !result.message && result.processed > 0) {
    notifySuccess(`Exported ${result.processed} file${result.processed === 1 ? '' : 's'}`);
    return;
  }
  notifyError(
    new Error(result.message || 'No files were copied. Check the originals and destination drive.'),
    result.processed ? 'Export incomplete' : 'Export failed',
  );
}

/** For a tiny export the completion can beat even the initial HTTP reply. */
export function claimExportJob(jobId: number, starting: string): void {
  const done = unclaimed.get(jobId);
  if (done) {
    unclaimed.delete(jobId);
    announce(done);
  } else {
    ownJobs.set(jobId, notifyInfo(starting));
  }
}

/** Receipts can also be replayed when the live connection returns. */
export function exportJobFinished(jobId: number, result: ExportResult): void {
  const toastId = ownJobs.get(jobId);
  if (toastId !== undefined) {
    ownJobs.delete(jobId);
    useFeedback.getState().dismiss(toastId);
    announce(result);
    return;
  }
  unclaimed.set(jobId, result);
  if (unclaimed.size > 20) {
    const oldest = unclaimed.keys().next().value;
    if (oldest !== undefined) unclaimed.delete(oldest);
  }
}
