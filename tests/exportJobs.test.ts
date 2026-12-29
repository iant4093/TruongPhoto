import { afterEach, describe, expect, it } from 'vitest';
import { claimExportJob, exportJobFinished } from '../src/lib/exportJobs';
import { clearProfileMemory } from '../src/lib/profileCache';
import { useFeedback } from '../src/store/feedback';

const messages = () => useFeedback.getState().toasts.map(({ tone, message }) => [tone, message]);
const complete = { status: 'completed', processed: 2 };

describe('folder export receipts', () => {
  afterEach(() => {
    clearProfileMemory();
    useFeedback.getState().clearAll();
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
