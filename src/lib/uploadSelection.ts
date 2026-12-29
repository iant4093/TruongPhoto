import type { UploadItemError } from '../types/api';
import { uploadMediaFiles } from './api';
import { profileGeneration } from './profileCache';

// Keep multipart forms and per-file responses bounded. A video larger than
// the target travels by itself, unchanged, and still streams to the server.
const MAX_FILES = 50;
const TARGET_BYTES = 128 * 1024 * 1024;

export interface UploadReport {
  uploaded: number;
  errors: UploadItemError[];
  unconfirmed: number;
  /** Names only. A partial receipt cannot identify exactly which files are missing. */
  filesToCheck: string[];
  unsent: File[];
  interruption?: unknown;
}

export interface TransferProgress {
  percent: number;
  saving: boolean;
}

/**
 * Never resend a request whose outcome is unknown. Only files beyond that
 * request are eligible for Continue. Retain counts, not full asset records.
 */
export async function uploadSelection(
  files: File[],
  signal: AbortSignal,
  progress: (value: TransferProgress) => void,
): Promise<UploadReport> {
  const generation = profileGeneration();
  const report: UploadReport = {
    uploaded: 0,
    errors: [],
    unconfirmed: 0,
    filesToCheck: [],
    unsent: [],
  };
  const total = files.reduce((sum, file) => sum + Math.max(1, file.size), 0);
  let sent = 0;
  for (let start = 0; start < files.length;) {
    if (generation !== profileGeneration()) throw new DOMException('Profile changed', 'AbortError');
    if (signal.aborted) {
      report.unsent = files.slice(start);
      break;
    }
    let end = start;
    let bytes = 0;
    while (end < files.length && end - start < MAX_FILES) {
      const size = Math.max(1, files[end].size);
      if (end > start && bytes + size > TARGET_BYTES) break;
      bytes += size;
      end++;
    }
    const batch = files.slice(start, end);
    const markUnconfirmed = (count: number) => {
      if (!count) return;
      report.unconfirmed += count;
      report.filesToCheck.push(...batch.map((f) => f.name));
    };
    try {
      const res = await uploadMediaFiles(batch, {
        signal,
        onProgress: (percent) => {
          if (signal.aborted || generation !== profileGeneration()) return;
          progress({
            percent: Math.min(100, Math.floor(((sent + (bytes * percent) / 100) * 100) / total)),
            saving: percent === 100,
          });
        },
      });
      if (
        !Array.isArray(res?.uploaded) ||
        !Array.isArray(res?.errors) ||
        res.uploaded.length + res.errors.length > end - start
      ) {
        throw new Error('The library returned an incomplete upload receipt.');
      }
      report.uploaded += res.uploaded.length;
      report.errors.push(...res.errors);
      markUnconfirmed(batch.length - res.uploaded.length - res.errors.length);
      sent += bytes;
      start = end;
      if (start < files.length)
        progress({ percent: Math.floor((sent * 100) / total), saving: false });
    } catch (error) {
      report.interruption = error;
      markUnconfirmed(batch.length);
      report.unsent = files.slice(end);
      break;
    }
  }
  return report;
}
