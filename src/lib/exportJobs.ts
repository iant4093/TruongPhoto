import { create } from 'zustand';
import { notifyError, notifyInfo, notifySuccess, useFeedback } from '../store/feedback';
import { ApiClientError, getExportReceipt, type ExportReceipt } from './api';
import { onProfileReset } from './profileCache';

interface ExportResult {
  status: string;
  processed: number;
  message?: string | null;
}

interface RecentExport {
  jobId: number;
  finishedAt: number;
  ok: boolean;
  summary: string;
  skipped: string[];
  choosing?: boolean;
}

interface Pending {
  toast?: number;
  ids: string[];
  timer?: ReturnType<typeof setTimeout>;
  misses: number;
}

/** Only this window keeps the selection. Do not persist filenames, paths or results. */
export const useRecentExports = create<{ items: RecentExport[] }>(() => ({ items: [] }));
const ownJobs = new Map<number, Pending>();
const unclaimed = new Map<number, ExportResult>();

onProfileReset(() => {
  for (const job of ownJobs.values()) {
    clearTimeout(job.timer);
    if (job.toast !== undefined) useFeedback.getState().dismiss(job.toast);
  }
  ownJobs.clear();
  unclaimed.clear();
  useRecentExports.setState({ items: [] });
});

export function dismissExport(jobId: number) {
  useRecentExports.setState(({ items }) => ({
    items: items.filter((item) => item.jobId !== jobId),
  }));
}

/** Prevent repeated clicks while the folder picker is open, even if the drawer remounts. */
export async function retryExport(jobId: number, start: (ids: string[]) => Promise<boolean>) {
  const item = useRecentExports.getState().items.find((row) => row.jobId === jobId);
  if (!item || item.choosing || !item.skipped.length) return;
  const choosing = { ...item, choosing: true };
  useRecentExports.setState(({ items }) => ({
    items: items.map((row) => (row === item ? choosing : row)),
  }));
  let accepted = false;
  try {
    accepted = await start(item.skipped);
  } finally {
    useRecentExports.setState(({ items }) => ({
      items: accepted
        ? items.filter((row) => row !== choosing)
        : items.map((row) => (row === choosing ? item : row)),
    }));
  }
}

function attachSkipped(row: RecentExport, ids: string[], receipt: ExportReceipt) {
  if (receipt.job_id !== row.jobId || receipt.status !== 'failed' || !receipt.skipped?.length)
    return;
  const skipped = new Set<string>();
  for (const index of receipt.skipped) {
    if (!Number.isInteger(index) || !ids[index]) return;
    skipped.add(ids[index]);
  }
  // A profile change, dismissal or a newer export can retire this row during the request.
  useRecentExports.setState(({ items }) => ({
    items: items.map((item) => (item === row ? { ...row, skipped: [...skipped] } : item)),
  }));
}

function finish(jobId: number, job: Pending, result: ExportResult, receipt?: ExportReceipt) {
  clearTimeout(job.timer);
  ownJobs.delete(jobId);
  if (job.toast !== undefined) useFeedback.getState().dismiss(job.toast);
  const ok = result.status === 'completed' && !result.message && result.processed > 0;
  const summary = ok
    ? `Exported ${result.processed} file${result.processed === 1 ? '' : 's'}`
    : result.message || 'No files were copied. Check the originals and destination drive.';
  const row: RecentExport = { jobId, ok, finishedAt: Date.now(), summary, skipped: [] };
  useRecentExports.setState(({ items }) => ({ items: [row, ...items].slice(0, 5) }));
  if (ok) {
    notifySuccess(summary);
    return;
  }
  notifyError(
    new Error(summary + (job.ids.length ? ' See Server Status.' : '')),
    result.processed ? 'Export incomplete' : 'Export failed',
  );
  if (result.status !== 'failed' || !job.ids.length) return;
  if (receipt) attachSkipped(row, job.ids, receipt);
  else
    void getExportReceipt(jobId)
      .then((detail) => attachSkipped(row, job.ids, detail))
      .catch(() => {});
}

// Progress normally comes from the socket. Recover a missed result without
// repeating a write. A restarted server cannot confirm a previous export.
function checkLater(jobId: number, job: Pending) {
  job.timer = setTimeout(async () => {
    try {
      const receipt = await getExportReceipt(jobId);
      if (ownJobs.get(jobId) !== job) return;
      if (receipt.job_id !== jobId) throw new Error('Unrecognized export');
      if (receipt.status !== 'running') {
        finish(jobId, job, receipt, receipt);
        return;
      }
      job.misses = 0;
    } catch (error) {
      if (ownJobs.get(jobId) !== job) return;
      if ((error instanceof ApiClientError && error.status === 404) || ++job.misses >= 4) {
        finish(jobId, job, {
          status: 'unknown',
          processed: 0,
          message:
            'The export result is unavailable. Check the destination folder before trying again.',
        });
        return;
      }
    }
    checkLater(jobId, job);
  }, 15_000);
}

/** A tiny copy can complete before the start response arrives. */
export function claimExportJob(jobId: number, starting: string, ids: string[] = []): void {
  const done = unclaimed.get(jobId);
  const job: Pending = { ids, misses: 0 };
  if (done) {
    unclaimed.delete(jobId);
    finish(jobId, job, done);
  } else {
    job.toast = notifyInfo(starting);
    ownJobs.set(jobId, job);
    checkLater(jobId, job);
  }
}

export function exportJobFinished(jobId: number, result: ExportResult): void {
  const job = ownJobs.get(jobId);
  if (job) {
    finish(jobId, job, result);
    return;
  }
  unclaimed.set(jobId, result);
  if (unclaimed.size > 20) {
    const oldest = unclaimed.keys().next().value;
    if (oldest !== undefined) unclaimed.delete(oldest);
  }
}
