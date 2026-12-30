import { notifyTrashed } from '../../lib/trashFeedback';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, Copy, RefreshCw, Trash2 } from 'lucide-react';
import { dismissDuplicates, getDuplicates, mediaThumbUrl, trashAssets } from '../../lib/api';
import { formatDateTime, plural } from '../../lib/format';
import { confirmAction, notifyError } from '../../store/feedback';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary, DuplicateGroup } from '../../types/api';
import { EmptyState, ViewHeader } from '../ui';
import { type CleanupTab, useCleanupTab } from '../../store/cleanupTab';
import { BlurryPanel } from './BlurryPanel';
import { MergeSuggestionsPanel } from './MergeSuggestionsPanel';
import { DuplicateCompare } from './DuplicateCompare';
import { TrashView } from './TrashView';

/** Groups rendered at first; more are added with "Show more". */
const PAGE_SIZE = 40;

const pixelCount = (a: AssetSummary): number => (a.width ?? 0) * (a.height ?? 0);

/**
 * The copy to suggest keeping: a favourite or higher-rated one, then the sharpest among copies
 * with (nearly) the most pixels, then the oldest. Burst shots share a size, so sharpness decides.
 */
function bestItemId(group: DuplicateGroup): string | undefined {
  const sharp = new Map(group.items.map((a, i) => [a.id, group.sharpness?.[i] ?? null]));
  const maxPixels = Math.max(...group.items.map(pixelCount));
  const bigEnough = (a: AssetSummary) => pixelCount(a) >= maxPixels * 0.9;
  return [...group.items].sort(
    (a, b) =>
      Number(b.is_favorite) - Number(a.is_favorite) ||
      (b.rating ?? 0) - (a.rating ?? 0) ||
      Number(bigEnough(b)) - Number(bigEnough(a)) ||
      (sharp.get(b.id) ?? -1) - (sharp.get(a.id) ?? -1) ||
      pixelCount(b) - pixelCount(a) ||
      a.capture_at_ms - b.capture_at_ms,
  )[0]?.id;
}

/** Whether sharpness, rather than size, picked the best copy (worth saying so). */
function pickedBySharpness(group: DuplicateGroup, bestId: string | undefined): boolean {
  if (!bestId || !group.sharpness) return false;
  const values = group.sharpness.filter((v): v is number => typeof v === 'number');
  return values.length > 1 && Math.max(...values) > Math.min(...values) * 1.15;
}

const groupKey = (g: DuplicateGroup) => g.items.map((a) => a.id).join('|');

const DuplicateGroupsPanel: React.FC = () => {
  const user = useAppStore((s) => s.user);
  const openLightbox = useAppStore((s) => s.openLightbox);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const canMutate = user?.role === 'admin' || user?.role === 'contributor';

  const [groups, setGroups] = useState<DuplicateGroup[]>([]);
  const [totalAssets, setTotalAssets] = useState(0);
  const [totalGroups, setTotalGroups] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [compare, setCompare] = useState<string | null>(null);
  const [busyGroup, setBusyGroup] = useState<string | null>(null);

  const [refreshing, setRefreshing] = useState(false);
  const loadSeqRef = useRef(0);
  const load = useCallback(async () => {
    const seq = ++loadSeqRef.current;
    setError(null);
    setRefreshing(true);
    try {
      const res = await getDuplicates();
      if (seq !== loadSeqRef.current) return;
      setGroups(res.groups);
      setTotalAssets(res.total_assets);
      setTotalGroups(res.total_groups ?? res.groups.length);
    } catch (err) {
      if (seq !== loadSeqRef.current) return;
      setError(errorMessage(err));
    } finally {
      if (seq === loadSeqRef.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, []);

  // Loaded once per visit (and by Refresh): acting on a group removes it in place, so the list
  // doesn't reshuffle or grow while you work through it.
  useEffect(() => {
    void load();
  }, [load]);

  // Changes made elsewhere (for example Move to Trash in the photo viewer) only remove photos
  // and groups that are gone; nothing is re-sorted or added until Refresh.
  const seenRevision = useRef(libraryRevision);
  useEffect(() => {
    if (seenRevision.current === libraryRevision) return;
    seenRevision.current = libraryRevision;
    let cancelled = false;
    getDuplicates()
      .then((res) => {
        if (cancelled) return;
        const still = new Set(res.groups.flatMap((g) => g.items.map((a) => a.id)));
        setGroups((prev) =>
          prev
            .map((g) => {
              const keep = g.items.map((a, i) => [a, i] as const).filter(([a]) => still.has(a.id));
              return {
                ...g,
                items: keep.map(([a]) => a),
                sharpness: g.sharpness
                  ? keep.map(([, i]) => g.sharpness?.[i] ?? null)
                  : g.sharpness,
              };
            })
            .filter((g) => g.items.length > 1),
        );
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [libraryRevision]);

  const bestIds = useMemo(() => {
    const map = new Map<string, string | undefined>();
    for (const g of groups) map.set(groupKey(g), bestItemId(g));
    return map;
  }, [groups]);

  const toggle = (id: string) =>
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const removeGroup = (key: string, removedIds: string[]) => {
    setGroups((prev) => prev.filter((g) => groupKey(g) !== key));
    setTotalAssets((n) => Math.max(0, n - removedIds.length));
    setTotalGroups((n) => Math.max(0, n - 1));
    setSelected((prev) => {
      const next = new Set(prev);
      removedIds.forEach((id) => next.delete(id));
      return next;
    });
  };

  const handleTrash = async (group: DuplicateGroup) => {
    const key = groupKey(group);
    const ids = group.items.filter((a) => selected.has(a.id)).map((a) => a.id);
    if (ids.length === 0) return;
    const keepsOne = ids.length < group.items.length;
    const confirmed = await confirmAction(
      `Move ${plural(ids.length, 'photo')} to Trash?`,
      'Move to Trash',
      keepsOne
        ? 'You can restore them from Recently Deleted until they are permanently removed.'
        : 'This moves every copy in this group. You can restore them from Recently Deleted until they are permanently removed.',
    );
    if (!confirmed) return;
    setBusyGroup(key);
    try {
      const res = await trashAssets(ids);
      notifyTrashed(res, `Moved ${plural(res.trashed_count, 'photo')} to Trash`, load);
      if (res.incomplete || res.trashed_count !== ids.length) await load();
      else
        removeGroup(
          key,
          group.items.map((a) => a.id),
        );
      bumpLibraryRevision();
      // This list already removed the group: skip the re-check the new revision would start.
      seenRevision.current = useAppStore.getState().libraryRevision;
    } catch (err) {
      notifyError(err, 'Could not move photos to Trash');
    } finally {
      setBusyGroup(null);
    }
  };

  const handleNotDuplicates = async (group: DuplicateGroup) => {
    const key = groupKey(group);
    setBusyGroup(key);
    try {
      await dismissDuplicates(group.items.map((a) => a.id));
      removeGroup(
        key,
        group.items.map((a) => a.id),
      );
    } catch (err) {
      notifyError(err, 'Could not save your answer');
    } finally {
      setBusyGroup(null);
    }
  };

  const selectAllButBest = (group: DuplicateGroup) => {
    const best = bestIds.get(groupKey(group));
    setSelected((prev) => {
      const next = new Set(prev);
      group.items.forEach((a) => {
        if (a.id === best) next.delete(a.id);
        else next.add(a.id);
      });
      return next;
    });
  };

  return (
    <div>
      <ViewHeader
        title="Duplicates"
        subtitle={
          loading
            ? ' '
            : groups.length > 0
              ? `${
                  totalGroups > groups.length
                    ? `Newest ${groups.length.toLocaleString()} of ${totalGroups.toLocaleString()} groups`
                    : plural(groups.length, 'group')
                } · ${plural(totalAssets, 'photo')} that look the same. Nothing is removed unless you choose Move to Trash.`
              : 'Burst shots and copies of the same photo show up here.'
        }
        actions={
          <button
            type="button"
            className="button"
            onClick={() => void load()}
            disabled={loading || refreshing}
          >
            <RefreshCw size={13} />
            <span>Refresh</span>
          </button>
        }
      />

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void load()}>
            Retry
          </button>
        </div>
      )}

      {loading ? (
        <div className="view-loading" role="status">
          Looking for duplicates…
        </div>
      ) : error && groups.length === 0 ? null : groups.length === 0 ? (
        <EmptyState
          icon={<Copy size={28} strokeWidth={1.3} />}
          title="No duplicates found"
          description="Photos that look the same (burst shots, re-saved or copied files) will be grouped here."
        />
      ) : (
        <div className="duplicate-groups">
          {groups.slice(0, visibleCount).map((group) => {
            const key = groupKey(group);
            const ids = group.items.map((a) => a.id);
            const best = bestIds.get(key);
            const selectedCount = group.items.filter((a) => selected.has(a.id)).length;
            const busy = busyGroup === key;
            return (
              <section key={key} className="duplicate-group" aria-label="Duplicate group">
                <div className="duplicate-group-head">
                  <span>
                    <strong>{group.identical ? 'Look identical' : 'Look alike'}</strong>
                    {' · '}
                    {plural(group.items.length, 'photo')}
                    {' · '}
                    {formatDateTime(group.items[0]?.capture_at_ms ?? 0)}
                  </span>
                  <button
                    type="button"
                    className="button"
                    aria-expanded={compare === key}
                    onClick={() => setCompare(compare === key ? null : key)}
                  >
                    {compare === key ? 'Close comparison' : 'Compare'}
                  </button>
                </div>
                {compare === key && <DuplicateCompare group={group} best={best} />}
                <div className="duplicate-group-items">
                  {group.items.map((asset) => {
                    const isSelected = selected.has(asset.id);
                    const dims =
                      asset.width && asset.height ? `${asset.width} × ${asset.height}` : null;
                    return (
                      <div
                        key={asset.id}
                        className={`duplicate-item${isSelected ? ' is-selected' : ''}`}
                      >
                        <button
                          type="button"
                          className="duplicate-item-thumb"
                          aria-label={`Open ${asset.title || 'photo'}`}
                          onClick={() => openLightbox(asset.id, ids)}
                        >
                          <img
                            src={mediaThumbUrl(asset.id, asset.thumb_v)}
                            alt={asset.title ?? 'Photo'}
                            loading="lazy"
                            decoding="async"
                          />
                        </button>
                        {canMutate && (
                          <button
                            type="button"
                            className="duplicate-item-check"
                            role="checkbox"
                            aria-checked={isSelected}
                            aria-label={isSelected ? 'Unselect' : 'Select for Trash'}
                            onClick={() => toggle(asset.id)}
                          >
                            {isSelected && <Check size={13} />}
                          </button>
                        )}
                        <div className="duplicate-item-meta">
                          {asset.id === best && (
                            <span className="duplicate-item-badge">
                              {pickedBySharpness(group, best) ? 'Sharpest' : 'Best quality'}
                            </span>
                          )}
                          <span>{formatDateTime(asset.capture_at_ms)}</span>
                          {dims && <span>{dims}</span>}
                          {asset.camera_model && <span>{asset.camera_model}</span>}
                        </div>
                      </div>
                    );
                  })}
                </div>
                {canMutate && (
                  <div className="duplicate-group-actions">
                    <button
                      type="button"
                      className="button"
                      disabled={busy}
                      onClick={() => selectAllButBest(group)}
                    >
                      Select all but best
                    </button>
                    <button
                      type="button"
                      className="button button-danger-quiet"
                      disabled={busy || selectedCount === 0}
                      onClick={() => void handleTrash(group)}
                    >
                      <Trash2 size={13} />
                      <span>
                        {selectedCount > 0
                          ? `Move ${plural(selectedCount, 'photo')} to Trash`
                          : 'Move to Trash'}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="button"
                      disabled={busy}
                      onClick={() => void handleNotDuplicates(group)}
                    >
                      Not duplicates
                    </button>
                  </div>
                )}
              </section>
            );
          })}
          {visibleCount < groups.length && (
            <button
              type="button"
              className="button"
              style={{ alignSelf: 'center' }}
              onClick={() => setVisibleCount((n) => n + PAGE_SIZE)}
            >
              Show more ({groups.length - visibleCount} left)
            </button>
          )}
        </div>
      )}
    </div>
  );
};

/** "Clean up": duplicates, possibly blurry photos, people who appear twice, and Trash. */
export const DuplicatesView: React.FC = () => {
  const tab = useCleanupTab((s) => s.tab);
  const setTab = useCleanupTab((s) => s.setTab);
  const isAdmin = useAppStore((s) => s.user?.role === 'admin');
  const tabs: ReadonlyArray<readonly [CleanupTab, string]> = [
    ['duplicates', 'Duplicates'],
    ['blurry', 'Possibly blurry'],
    ...(isAdmin ? ([['people', 'Same person?']] as const) : []),
    ['deleted', 'Recently deleted'],
  ];
  const current = tab === 'people' && !isAdmin ? 'duplicates' : tab;
  const [focused, setFocused] = useState<CleanupTab | null>(null);
  // Focusing another tab should not start a scan or discard an unfinished review.
  // Let the button's native Enter and Space handling activate it.
  const moveFocus = (event: React.KeyboardEvent<HTMLButtonElement>, i: number) => {
    const count = tabs.length;
    let target: number;
    switch (event.key) {
      case 'ArrowLeft':
        target = (i + count - 1) % count;
        break;
      case 'ArrowRight':
        target = (i + 1) % count;
        break;
      case 'Home':
        target = 0;
        break;
      case 'End':
        target = count - 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    const buttons =
      event.currentTarget.parentElement?.querySelectorAll<HTMLButtonElement>('[role="tab"]');
    buttons?.[target]?.focus();
  };
  return (
    <div>
      <div
        className="cleanup-tabs"
        role="tablist"
        aria-label="Clean up"
        onBlur={(event) => {
          if (
            !(event.relatedTarget instanceof Node) ||
            !event.currentTarget.contains(event.relatedTarget)
          )
            setFocused(null);
        }}
      >
        {tabs.map(([key, label], i) => (
          <button
            key={key}
            id={`cleanup-tab-${key}`}
            type="button"
            role="tab"
            aria-selected={current === key}
            aria-controls={`cleanup-panel-${key}`}
            tabIndex={(focused ?? current) === key ? 0 : -1}
            className={`year-chip${current === key ? ' is-active' : ''}`}
            onClick={() => setTab(key)}
            onFocus={() => setFocused(key)}
            onKeyDown={(event) => moveFocus(event, i)}
          >
            {label}
          </button>
        ))}
      </div>
      {tabs.map(([key]) => (
        <div
          key={key}
          role="tabpanel"
          id={`cleanup-panel-${key}`}
          aria-labelledby={`cleanup-tab-${key}`}
          hidden={current !== key}
          tabIndex={current === key ? 0 : -1}
        >
          {current === key && (
            <>
              {key === 'duplicates' && <DuplicateGroupsPanel />}
              {key === 'blurry' && (
                <>
                  <ViewHeader title="Possibly blurry photos" />
                  <BlurryPanel />
                </>
              )}
              {key === 'people' && (
                <>
                  <ViewHeader title="Review possible matches" />
                  <MergeSuggestionsPanel />
                </>
              )}
              {key === 'deleted' && <TrashView />}
            </>
          )}
        </div>
      ))}
    </div>
  );
};
