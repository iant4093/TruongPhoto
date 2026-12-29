import { FolderOutput, X } from 'lucide-react';
import { dismissExport, retryExport, useRecentExports } from '../lib/exportJobs';
import { exportPhotosToFolder } from '../lib/exportPhotos';
import { formatDateTime, plural } from '../lib/format';

/** Results outlive the toast, not the signed-in window. */
export function RecentExports() {
  const items = useRecentExports((state) => state.items);
  if (!items.length) return null;
  return (
    <section className="status-section" aria-label="Recent exports">
      <h4 className="row">
        <FolderOutput size={12} aria-hidden="true" /> Recent exports
      </h4>
      <ul className="export-receipts">
        {items.map((item) => {
          const time = new Date(item.finishedAt);
          return (
            <li key={item.jobId}>
              <div className="export-receipt-heading">
                <span className={item.ok ? undefined : 'export-receipt-warning'}>
                  {item.ok ? item.summary : 'Check export'}
                </span>
                <time dateTime={time.toISOString()} title={formatDateTime(item.finishedAt)}>
                  {time.toLocaleTimeString()}
                </time>
                <button
                  type="button"
                  className="icon-button"
                  aria-label={`Dismiss export from ${time.toLocaleTimeString()}`}
                  title="Dismiss result"
                  disabled={item.choosing}
                  onClick={() => dismissExport(item.jobId)}
                >
                  <X size={14} />
                </button>
              </div>
              {!item.ok && <p>{item.summary}</p>}
              {item.skipped.length > 0 && (
                <button
                  type="button"
                  className="button"
                  disabled={item.choosing}
                  onClick={() =>
                    void retryExport(item.jobId, (ids) =>
                      exportPhotosToFolder(ids, plural(ids.length, 'skipped item')),
                    )
                  }
                >
                  {item.choosing
                    ? 'Choosing folder…'
                    : `Retry ${plural(item.skipped.length, 'skipped item')}…`}
                </button>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
