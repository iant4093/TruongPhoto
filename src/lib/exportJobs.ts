import { notifyError, notifySuccess } from '../store/feedback';

/** How an export ended, as reported by its last progress event. */
export interface ExportResult {
  status: string;
  processed: number;
  message?: string | null;
}

/** Ids of exports started from this window, so only it announces when they finish. */
const ownJobs = new Set<number>();
/** Exports that finished before this window learned their id (tiny exports can be that fast). */
const unclaimed = new Map<number, ExportResult>();

function announce(result: ExportResult): void {
  if (result.status === 'completed') {
    notifySuccess(
      result.message
        ? `Export finished: ${result.message}`
        : `Exported ${result.processed} file${result.processed === 1 ? '' : 's'}`,
    );
  } else if (result.status === 'failed') {
    notifyError(new Error(result.message ?? 'No files could be copied'), 'Export failed');
  }
}

/** Called once the export with `jobId` was started from this window. */
export function claimExportJob(jobId: number): void {
  const done = unclaimed.get(jobId);
  if (done) {
    unclaimed.delete(jobId);
    announce(done);
  } else {
    ownJobs.add(jobId);
  }
}

/** Called for every finished export the server reports. */
export function exportJobFinished(jobId: number, result: ExportResult): void {
  if (ownJobs.delete(jobId)) {
    announce(result);
    return;
  }
  unclaimed.set(jobId, result);
  if (unclaimed.size > 20) {
    const oldest = unclaimed.keys().next().value;
    if (oldest !== undefined) unclaimed.delete(oldest);
  }
}
