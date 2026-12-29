// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { RecentExports } from '../src/components/RecentExports';
import * as api from '../src/lib/api';
import * as desktop from '../src/lib/tauri';
import { exportJobFinished } from '../src/lib/exportJobs';
import { exportPhotosToFolder } from '../src/lib/exportPhotos';
import { clearProfileMemory } from '../src/lib/profileCache';
import { useFeedback } from '../src/store/feedback';

afterEach(() => {
  cleanup();
  clearProfileMemory();
  useFeedback.getState().clearAll();
});

it('keeps an incomplete export after its toast and asks for a folder only for skipped items', async () => {
  vi.spyOn(desktop, 'isTauri').mockReturnValue(true);
  const pick = vi
    .spyOn(desktop, 'pickFolderDialog')
    .mockResolvedValueOnce('/first')
    .mockResolvedValueOnce(null)
    .mockResolvedValue('/other');
  const send = vi
    .spyOn(api, 'startExport')
    .mockResolvedValueOnce({ job_id: -1, total_files: 3 })
    .mockResolvedValue({ job_id: -2, total_files: 1 });
  vi.spyOn(api, 'getExportReceipt').mockResolvedValue({
    job_id: -1,
    processed: 2,
    total: 3,
    status: 'failed',
    message: 'Missing original.',
    skipped: [1],
  });
  await exportPhotosToFolder(['pair', 'pair', 'missing'], 'selection');
  expect(send).toHaveBeenCalledWith(['pair', 'missing'], '/first', true);
  exportJobFinished(-1, { status: 'failed', processed: 2, message: 'Missing original.' });
  useFeedback.getState().clearAll();
  render(<RecentExports />);
  expect(screen.getByText('Missing original.')).toBeTruthy();
  const retry = () => screen.findByRole('button', { name: /Retry 1 skipped item/ });
  fireEvent.click(await retry());
  await retry();
  expect(send).toHaveBeenCalledTimes(1);
  fireEvent.click(await retry());
  await waitFor(() => expect(send).toHaveBeenLastCalledWith(['missing'], '/other', true));
  expect(pick).toHaveBeenCalledTimes(3);
  await waitFor(() => expect(screen.queryByText('Missing original.')).toBeNull());
  act(() => exportJobFinished(-2, { status: 'completed', processed: 1 }));
  expect(screen.getByText('Exported 1 file')).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: /Dismiss export/ }));
  expect(screen.queryByRole('region', { name: 'Recent exports' })).toBeNull();
});
