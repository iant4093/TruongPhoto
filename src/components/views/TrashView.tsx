import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, RotateCcw, Trash2 } from 'lucide-react';
import { listTrash, mediaThumbUrl, purgeTrashAssets, restoreTrashAssets } from '../../lib/api';
import { formatDateTime, plural, systemTrashName } from '../../lib/format';
import { profileGeneration } from '../../lib/profileCache';
import { confirmAction, notifySuccess } from '../../store/feedback';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { TrashPreview } from '../../types/api';
import { openContextMenu } from '../PhotoMenu';
import { EmptyState, Thumb, ViewHeader } from '../ui';

const MS_PER_DAY = 86_400_000;
/** Cards drawn at a time: tens of thousands of trashed photos would freeze the page. */
const TRASH_PAGE = 300;

function computeDaysLeft(deletedAtMs: number | null): number {
  if (!deletedAtMs || !Number.isFinite(deletedAtMs)) return 30;
  const daysElapsed = Math.max(0, Math.floor((Date.now() - deletedAtMs) / MS_PER_DAY));
  return Math.max(0, 30 - daysElapsed);
}

export const TrashView: React.FC = () => {
  const user = useAppStore((s) => s.user);
  const folders = useAppStore((s) => s.folders);
  const serverPlatform = useAppStore((s) => s.systemInfo?.platform);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  const canRestore = user?.role === 'admin' || user?.role === 'contributor';
  const isAdmin = user?.role === 'admin';

  const [items, setItems] = useState<TrashPreview[]>([]);
  const [totalCount, setTotalCount] = useState(0);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string[] | null>(null);
  const [selectedIds, setSelectedIds] = useState<Map<string, number>>(() => new Map());
  const requestRef = useRef<AbortController | null>(null);
  const actionRef = useRef(false);
  const [shownCount, setShownCount] = useState(TRASH_PAGE);
  const loadedOnceRef = useRef(false);

  const load = useCallback(async () => {
    requestRef.current?.abort();
    const controller = new AbortController();
    requestRef.current = controller;
    if (!loadedOnceRef.current) {
      setLoading(true);
    }
    setError(null);
    try {
      const res = await listTrash(controller.signal);
      if (controller.signal.aborted) return;
      loadedOnceRef.current = true;
      setItems(res.items);
      setTotalCount(res.total_count);
      // Keep what's still ticked: a refresh (a scan, another device) mustn't wipe a selection.
      setSelectedIds((prev) => {
        if (prev.size === 0) return prev;
        const next = new Map<string, number>();
        for (const item of res.items) {
          if (prev.get(item.id) === item.deleted_at_ms) next.set(item.id, item.deleted_at_ms);
        }
        return next;
      });
    } catch (err) {
      if (controller.signal.aborted) return;
      setError(errorMessage(err));
    } finally {
      if (!controller.signal.aborted) {
        requestRef.current = null;
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    if (busy) return;
    void load();
    return () => {
      requestRef.current?.abort();
      requestRef.current = null;
    };
  }, [load, libraryRevision, busy]);

  const folderById = useMemo(() => {
    const map = new Map<string, (typeof folders)[number]>();
    for (const f of folders) map.set(f.id, f);
    return map;
  }, [folders]);

  const toggleSelect = (item: TrashPreview) => {
    if (actionRef.current) return;
    setSelectedIds((prev) => {
      const next = new Map(prev);
      if (next.has(item.id)) next.delete(item.id);
      else next.set(item.id, item.deleted_at_ms);
      return next;
    });
  };

  const toggleSelectAll = () => {
    if (selectedIds.size === items.length) {
      setSelectedIds(new Map());
    } else {
      setSelectedIds(new Map(items.map((a) => [a.id, a.deleted_at_ms])));
    }
  };

  const pending = useMemo(() => items.filter((item) => item.purge_pending), [items]);
  const restorableCount =
    selectedIds.size - pending.filter((item) => selectedIds.has(item.id)).length;
  const protectedItems = useMemo(() => items.filter((item) => item.rescan_required), [items]);
  const allProtected = items.length > 0 && protectedItems.length === items.length;
  const offlineProtected = protectedItems.some(
    (item) => folderById.get(item.folder_id)?.is_offline,
  );
  const removableCount =
    selectedIds.size - protectedItems.filter((item) => selectedIds.has(item.id)).length;
  const selection = () => items.filter((a) => selectedIds.get(a.id) === a.deleted_at_ms);

  const runAction = async (action: () => Promise<{ summary: string; warnings: string[] }>) => {
    if (actionRef.current) return;
    actionRef.current = true;
    const generation = profileGeneration();
    setBusy(true);
    setNotice(null);
    try {
      const { summary, warnings } = await action();
      if (generation !== profileGeneration()) return;
      if (warnings.length) setNotice([summary, ...warnings]);
      else notifySuccess(summary);
    } catch (err) {
      if (generation === profileGeneration())
        setNotice([errorMessage(err), 'Check the refreshed list before trying again.']);
    } finally {
      actionRef.current = false;
      setBusy(false);
      if (generation === profileGeneration()) bumpLibraryRevision();
    }
  };

  const handleRestore = (target: TrashPreview[]) => {
    const selected = target.filter((item) => !item.purge_pending);
    if (!canRestore || !selected.length) return;
    return runAction(async () => {
      const { restored_count, failure } = await restoreTrashAssets(
        selected.map((item) => item.id),
        undefined,
        new Map(selected.map((item) => [item.id, item.deleted_at_ms])),
      );
      return restored_count === selected.length && !failure
        ? {
            summary: `Restored ${plural(restored_count, 'item')}${selected.some((item) => item.rescan_required) ? '. Checking the original files…' : ''}`,
            warnings: [],
          }
        : {
            summary: `Restored ${restored_count} of ${plural(selected.length, 'item')}.`,
            warnings: [failure ?? 'Some items changed or are already being removed.'],
          };
    });
  };

  const handlePurge = async (target: TrashPreview[], empty = false) => {
    if (!isAdmin || !target.length || actionRef.current) return;
    const generation = profileGeneration();
    const removable = target.filter((item) => !item.rescan_required);
    if (!removable.length) return;
    const kept = target.length - removable.length;
    const reviewed = removable.map(({ id, deleted_at_ms, folder_id, allow_disk_delete }) => ({
      id,
      deleted_at_ms,
      folder_id,
      allow_disk_delete: allow_disk_delete ?? folderById.get(folder_id)?.allow_disk_delete ?? false,
    }));
    const disk = new Set<string>();
    const libraryOnly = new Set<string>();
    let diskItems = 0;
    for (const item of reviewed) {
      if (item.allow_disk_delete) diskItems++;
      (item.allow_disk_delete ? disk : libraryOnly).add(
        folderById.get(item.folder_id)?.name ?? item.folder_id,
      );
    }
    const names = (folders: Set<string>) => {
      const first = [...folders].slice(0, 4).join(', ');
      return folders.size > 4 ? `${first} and ${folders.size - 4} more folders` : first;
    };
    const destination = systemTrashName(serverPlatform);
    const scope = [];
    if (disk.size)
      scope.push(
        `Original files for ${plural(diskItems, 'item')} in ${names(disk)} will move to ${destination}.`,
      );
    if (libraryOnly.size)
      scope.push(
        `Original files for ${plural(reviewed.length - diskItems, 'item')} in ${names(libraryOnly)} will stay on disk and be hidden from the library.`,
      );
    if (kept) scope.push(`${plural(kept, 'protected item')} will stay in Trash.`);
    scope.push('You can’t restore removed items from TruongPhoto.');
    const ok = await confirmAction(
      empty
        ? kept
          ? `Remove ${plural(reviewed.length, 'item')} and keep ${kept} protected?`
          : `Empty Trash (${plural(reviewed.length, 'item')})?`
        : `Remove ${plural(reviewed.length, 'item')} from Trash?`,
      empty && !kept ? 'Empty Trash' : 'Remove from Trash',
      scope.join(' '),
    );
    if (!ok || generation !== profileGeneration()) return;
    await runAction(async () => {
      const { purged_count, disk_deleted_files, db_only_assets, partial_errors } =
        await purgeTrashAssets(reviewed);
      const summary = [
        purged_count === reviewed.length
          ? `Removed ${plural(purged_count, 'item')} from Trash.`
          : `Removed ${purged_count} of ${plural(reviewed.length, 'item')} from Trash.`,
        disk_deleted_files ? `Moved ${plural(disk_deleted_files, 'file')} to ${destination}.` : '',
        db_only_assets ? `Kept originals for ${plural(db_only_assets, 'item')} on disk.` : '',
      ]
        .filter(Boolean)
        .join(' ');
      const warnings = partial_errors.slice(0, 5);
      if (partial_errors.length > 5)
        warnings.push(`${plural(partial_errors.length - 5, 'more issue')} occurred.`);
      if (!warnings.length && purged_count !== reviewed.length)
        warnings.push('Some items changed or are still in Trash.');
      return { summary, warnings };
    });
  };

  return (
    <div className={allProtected ? 'trash-view all-protected' : 'trash-view'}>
      <ViewHeader
        title="Recently deleted"
        subtitle={
          loading && items.length === 0
            ? '\u00A0'
            : allProtected
              ? plural(totalCount, 'trashed item')
              : `${plural(totalCount, 'trashed item')} · ${protectedItems.length ? 'Only unprotected items expire after 30 days' : 'Automatic cleanup after 30 days'}`
        }
        actions={
          items.length > 0 ? (
            <>
              {canRestore && (
                <>
                  <button
                    type="button"
                    className="button"
                    disabled={busy}
                    onClick={toggleSelectAll}
                  >
                    {selectedIds.size === items.length
                      ? 'Deselect All'
                      : allProtected
                        ? 'Select protected'
                        : 'Select All'}
                  </button>
                  <button
                    type="button"
                    className="button button-primary"
                    disabled={busy || restorableCount === 0}
                    onClick={() => void handleRestore(selection())}
                  >
                    <RotateCcw size={14} />
                    <span>Restore ({restorableCount})</span>
                  </button>
                </>
              )}
              {isAdmin && (
                <>
                  <button
                    type="button"
                    className="button button-danger"
                    disabled={busy || removableCount === 0}
                    onClick={() => void handlePurge(selection())}
                  >
                    <Trash2 size={14} />
                    <span>Remove from Trash</span>
                  </button>
                  <button
                    type="button"
                    className="button button-danger-quiet"
                    disabled={busy || protectedItems.length === items.length}
                    onClick={() => void handlePurge(items, true)}
                  >
                    <span>Empty Trash</span>
                  </button>
                </>
              )}
            </>
          ) : undefined
        }
      />

      {busy && (
        <div className="view-subtitle" role="status">
          Updating Trash…
        </div>
      )}
      {notice && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <div>
            <strong>{notice[0]}</strong>
            {notice.slice(1).map((line, i) => (
              <div key={i}>{line}</div>
            ))}
          </div>
          <button type="button" className="button" onClick={() => setNotice(null)}>
            Dismiss
          </button>
        </div>
      )}
      {protectedItems.length > 0 && (
        <div className="trash-protected" role="status">
          <div>
            <strong>{plural(protectedItems.length, 'item')} protected from cleanup</strong>
            <p>
              {protectedItems.length === 1
                ? 'The file may have changed.'
                : 'The files may have changed.'}{' '}
              {canRestore
                ? offlineProtected
                  ? 'Reconnect the drive and restore to refresh the previews.'
                  : protectedItems.length === 1
                    ? 'Restore to refresh the preview.'
                    : 'Restore to refresh the previews.'
                : 'Ask the library owner to check the originals.'}
            </p>
          </div>
          {canRestore && !allProtected && (
            <button
              type="button"
              className="button"
              disabled={busy}
              onClick={() =>
                setSelectedIds(new Map(protectedItems.map((item) => [item.id, item.deleted_at_ms])))
              }
            >
              Select protected
            </button>
          )}
        </div>
      )}
      {pending.length > 0 && (
        <p className="view-subtitle">
          Cleanup is pending for {plural(pending.length, 'item')}. Some files may have moved to{' '}
          {systemTrashName(serverPlatform)}. These items can’t be restored from here.
        </p>
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" disabled={busy} onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {loading ? (
        <div className="view-loading" role="status">
          Loading trash…
        </div>
      ) : items.length > 0 ? (
        <>
          <div className="library-grid-shell">
            {items.slice(0, shownCount).map((asset) => {
              const isSelected = selectedIds.has(asset.id);
              const daysLeft = computeDaysLeft(asset.deleted_at_ms);
              const folder = folderById.get(asset.folder_id);

              return (
                <div
                  key={asset.id}
                  className="card"
                  style={{
                    position: 'relative',
                    outline: isSelected ? '2px solid var(--accent-blue)' : undefined,
                    outlineOffset: isSelected ? -2 : undefined,
                  }}
                  onContextMenu={(e) => {
                    if (busy) return;
                    const entries = [];
                    if (canRestore && !asset.purge_pending) {
                      entries.push({
                        id: 'trash-restore',
                        label: 'Restore to Library',
                        icon: <RotateCcw size={14} />,
                        onSelect: () => handleRestore([asset]),
                      });
                    }
                    if (isAdmin && !asset.rescan_required) {
                      if (entries.length > 0) {
                        entries.push({ type: 'separator' as const, id: 'trash-sep' });
                      }
                      entries.push({
                        id: 'trash-purge',
                        label: 'Remove from Trash',
                        icon: <Trash2 size={14} />,
                        danger: true,
                        onSelect: () => handlePurge([asset]),
                      });
                    }
                    if (entries.length > 0) openContextMenu(e, entries);
                  }}
                >
                  <div
                    style={{ position: 'relative', cursor: canRestore ? 'pointer' : undefined }}
                    onClick={canRestore && !busy ? () => toggleSelect(asset) : undefined}
                  >
                    <Thumb
                      src={mediaThumbUrl(asset.id)}
                      alt={asset.title ?? 'Trashed asset'}
                      height={160}
                      lazy
                    />

                    {canRestore && (
                      <button
                        type="button"
                        className={`tile-select-btn${isSelected ? ' is-selected' : ''}`}
                        style={{ opacity: 1 }}
                        aria-label={`${isSelected ? 'Deselect' : 'Select'} ${asset.title || formatDateTime(asset.capture_at_ms)} from ${folder?.name || 'Trash'}`}
                        aria-pressed={isSelected}
                        aria-description={
                          asset.rescan_required
                            ? 'Protected from cleanup. Restore to check this file.'
                            : undefined
                        }
                        disabled={busy}
                        onClick={(e) => {
                          e.stopPropagation();
                          toggleSelect(asset);
                        }}
                      >
                        {isSelected && <Check size={12} strokeWidth={2.5} />}
                      </button>
                    )}

                    <span
                      className="trash-countdown-badge"
                      style={{ position: 'absolute', left: 8, bottom: 8 }}
                    >
                      {asset.purge_pending
                        ? 'Cleanup pending'
                        : asset.rescan_required
                          ? 'Protected'
                          : `${plural(daysLeft, 'day')} left`}
                    </span>
                  </div>

                  <div className="card-body" style={{ padding: 10 }}>
                    <div className="row" style={{ justifyContent: 'space-between', gap: 6 }}>
                      <span
                        style={{
                          fontSize: 12,
                          fontWeight: 500,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {asset.title || formatDateTime(asset.capture_at_ms)}
                      </span>
                    </div>
                    <div className="view-subtitle" style={{ marginTop: 4 }}>
                      {folder ? `${folder.name} · ` : ''}
                      {asset.deleted_at_ms ? `Deleted ${formatDateTime(asset.deleted_at_ms)}` : ''}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
          {items.length > shownCount && (
            <button
              type="button"
              className="button"
              style={{ marginTop: 12 }}
              onClick={() => setShownCount((n) => n + TRASH_PAGE)}
            >
              Show more ({(items.length - shownCount).toLocaleString()} more)
            </button>
          )}
        </>
      ) : error ? null : (
        <EmptyState
          icon={<Trash2 size={28} strokeWidth={1.3} />}
          title="Trash is empty"
          description="Deleted items stay here for 30 days."
        />
      )}
    </div>
  );
};
