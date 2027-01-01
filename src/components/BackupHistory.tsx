import { useEffect, useState } from 'react';
import { listBackups } from '../lib/api';
import { formatBytes, formatDateTime } from '../lib/format';
import { errorMessage } from '../store/useAppStore';
import type { BackupListResponse } from '../types/api';

/** A backup drive may be disconnected. Only scan it while this section is open. */
export function BackupHistory() {
  const [history, setHistory] = useState<BackupListResponse>();
  const [error, setError] = useState<string>();
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    void listBackups(signal).then(
      (res) => {
        if (!signal.aborted) setHistory(res);
      },
      (err) => {
        if (!signal.aborted) setError(errorMessage(err) || 'Could not load backup history.');
      },
    );
    return () => controller.abort();
  }, [attempt]);

  return (
    <div className="stack" style={{ borderTop: '1px solid var(--border)', paddingTop: 12 }}>
      <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'wrap' }}>
        <div className="workspace-label">Backup Snapshot History</div>
        <button
          type="button"
          className="button"
          disabled={!history && !error}
          onClick={() => {
            setError(undefined);
            setHistory(undefined);
            setAttempt((value) => value + 1);
          }}
        >
          {error ? 'Retry backup history' : 'Refresh backup history'}
        </button>
      </div>
      {error ? (
        <div className="error-banner" role="alert">
          {error}
        </div>
      ) : !history ? (
        <div className="view-subtitle" role="status">
          Loading backup history…
        </div>
      ) : history.directory_missing ? (
        <div className="view-subtitle" role="status" style={{ overflowWrap: 'anywhere' }}>
          Backup folder not found at <strong>{history.backup_dir}</strong>. The first backup creates
          it. If you already have backups, check that the drive is connected.
        </div>
      ) : history.items.length === 0 ? (
        <div className="view-subtitle" role="status">
          No backup snapshots found yet.
        </div>
      ) : (
        <div style={{ overflowX: 'auto' }}>
          <table className="backup-table" aria-label="Backup snapshots">
            <thead>
              <tr>
                <th>Filename</th>
                <th>Size</th>
                <th>Created</th>
              </tr>
            </thead>
            <tbody>
              {history.items.map((snap) => (
                <tr key={snap.filename}>
                  <td>
                    {snap.filename}
                    <span className="backup-contents">
                      {snap.includes_vectors ? 'Includes analysis' : 'Database only'}
                    </span>
                  </td>
                  <td>{formatBytes(snap.size_bytes)}</td>
                  <td>{formatDateTime(snap.created_at_ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
