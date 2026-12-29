import { afterEach, describe, expect, it, vi } from 'vitest';
import * as api from '../src/lib/api';
import {
  claimExportJob,
  exportJobFinished,
  useRecentExports,
  retryExport,
  dismissExport,
} from '../src/lib/exportJobs';
import { clearProfileMemory } from '../src/lib/profileCache';
import { useFeedback } from '../src/store/feedback';

const messages = () => useFeedback.getState().toasts.map(({ tone, message }) => [tone, message]);
const complete = { status: 'completed', processed: 2 };

describe('folder export receipts', () => {
  afterEach(() => {
    clearProfileMemory();
    useFeedback.getState().clearAll();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('announces only the result when copying finishes before the start response', () => {
    exportJobFinished(-2, complete);
    expect(messages()).toEqual([]);
    claimExportJob(-2, 'Exporting…');
    expect(messages()).toEqual([['success', 'Exported 2 files']]);
  });

  it('replaces the right pending notice once, even after reconnection', () => {
    claimExportJob(-4, 'First export');
    claimExportJob(-5, 'Second export');
    exportJobFinished(-4, complete);
    exportJobFinished(-4, complete);
    exportJobFinished(-6, complete);
    expect(messages()).toEqual([
      ['info', 'Second export'],
      ['success', 'Exported 2 files'],
    ]);
    exportJobFinished(-5, {
      status: 'failed',
      processed: 1,
      message: 'Copied 1 file. A clip is missing.',
    });
    expect(messages()).toEqual([
      ['success', 'Exported 2 files'],
      ['error', 'Export incomplete: Copied 1 file. A clip is missing.'],
    ]);
  });

  it('does not treat zero files or a partial result from an earlier server as success', () => {
    for (const job of [-9, -8]) {
      claimExportJob(job, 'Exporting…');
      exportJobFinished(
        job,
        job === -9 ? { ...complete, processed: 0 } : { ...complete, message: 'One file missing' },
      );
    }
    expect(messages().map(([tone]) => tone)).toEqual(['error', 'error']);
  });

  it('fetches missing positions only for an owned, failed copy and retires a retry once', async () => {
    const detail = vi.spyOn(api, 'getExportReceipt').mockResolvedValue({
      job_id: -7,
      status: 'failed',
      processed: 2,
      total: 5,
      message: 'Check files.',
      skipped: [1, 3],
    });
    const partial = { status: 'failed', processed: 2, message: 'Check files.' };
    exportJobFinished(-7, partial);
    exportJobFinished(-8, partial);
    expect(detail).not.toHaveBeenCalled();
    claimExportJob(-7, 'Starting', ['done', 'second', 'partial', 'fourth']);
    await vi.waitFor(() =>
      expect(useRecentExports.getState().items[0].skipped).toEqual(['second', 'fourth']),
    );
    expect(detail).toHaveBeenCalledTimes(1);
    expect(detail).toHaveBeenCalledWith(-7);
    const start = vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true);
    await retryExport(-7, start);
    expect(useRecentExports.getState().items).toHaveLength(1);
    await Promise.all([retryExport(-7, start), retryExport(-7, start)]);
    expect(start.mock.calls).toEqual([[['second', 'fourth']], [['second', 'fourth']]]);
    expect(useRecentExports.getState().items).toHaveLength(0);
  });

  it('recovers a lost final event by reading only, then ignores late replays', async () => {
    vi.useFakeTimers();
    const job = {
      job_id: -11,
      status: 'running',
      processed: 1,
      total: 2,
      message: null,
      skipped: [],
    };
    const check = vi
      .spyOn(api, 'getExportReceipt')
      .mockResolvedValueOnce(job)
      .mockResolvedValue({ ...job, ...complete });
    claimExportJob(-11, 'Starting', ['a', 'b']);
    await vi.advanceTimersByTimeAsync(30_000);
    exportJobFinished(-11, complete);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(check).toHaveBeenCalledTimes(2);
    expect(messages()).toEqual([['success', 'Exported 2 files']]);
    expect(useRecentExports.getState().items).toHaveLength(1);
    dismissExport(-11);
    expect(useRecentExports.getState().items).toHaveLength(0);
  });

  it('never offers an uncertain retry after a restart or a different profile', async () => {
    vi.useFakeTimers();
    const check = vi
      .spyOn(api, 'getExportReceipt')
      .mockRejectedValueOnce(new api.ApiClientError(404, 'NOT_FOUND', 'expired'));
    claimExportJob(-14, 'Exporting', ['photo-a']);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(useRecentExports.getState().items[0]).toMatchObject({ ok: false, skipped: [] });
    expect(messages()[0][1]).toMatch(/destination folder/);
    claimExportJob(-15, 'Starting', ['photo-b']);
    clearProfileMemory();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(check).toHaveBeenCalledTimes(1);
    expect(useRecentExports.getState().items).toEqual([]);
  });

  it('limits recent results to five and drops an older delayed lookup', async () => {
    const detail = vi
      .spyOn(api, 'getExportReceipt')
      .mockResolvedValue({
        job_id: -18,
        status: 'failed',
        processed: 0,
        total: 1,
        message: null,
        skipped: [0],
      });
    claimExportJob(-18, 'Starting', ['private']);
    exportJobFinished(-18, { status: 'failed', processed: 0 });
    clearProfileMemory();
    for (let i = 1; i <= 8; i++) {
      claimExportJob(-i, 'New');
      exportJobFinished(-i, complete);
    }
    await Promise.resolve();
    expect(detail).toHaveBeenCalledTimes(1);
    expect(useRecentExports.getState().items.map((i) => i.jobId)).toEqual([-8, -7, -6, -5, -4]);
    expect(useRecentExports.getState().items.every((i) => i.skipped.length === 0)).toBe(true);
  });

  it('forgets pending jobs and unclaimed receipts when the profile changes', () => {
    claimExportJob(-3, 'Exporting private photos');
    exportJobFinished(-1, complete);
    clearProfileMemory();
    exportJobFinished(-3, complete);
    expect(messages()).toEqual([]);
    claimExportJob(-1, 'New export');
    expect(messages()).toEqual([['info', 'New export']]);
  });
});
