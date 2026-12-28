import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Star } from 'lucide-react';
import { listAssets } from '../../lib/api';
import { patchFavoritesList, type DroppedFavorite } from '../../lib/assetPatches';
import { plural } from '../../lib/format';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary } from '../../types/api';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { EmptyState, ViewHeader } from '../ui';

export const FavoritesView: React.FC = () => {
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  const [items, setItems] = useState<AssetSummary[]>([]);
  const [totalCount, setTotalCount] = useState(0);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [loadMoreError, setLoadMoreError] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const seqRef = useRef(0);
  const hasLoadedOnceRef = useRef(false);

  const load = useCallback(async () => {
    const seq = ++seqRef.current;
    if (!hasLoadedOnceRef.current) {
      setLoading(true);
    }
    setLoadingMore(false);
    setError(null);
    setLoadMoreError(false);
    try {
      const res = await listAssets({ favorite: true, limit: 120 });
      if (seq !== seqRef.current) return;
      hasLoadedOnceRef.current = true;
      setItems(res.items);
      setNextCursor(res.next_cursor);
      setTotalCount(res.total_count);
    } catch (err) {
      if (seq !== seqRef.current) return;
      setError(errorMessage(err));
    } finally {
      if (seq === seqRef.current) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load, libraryRevision]);

  const handleLoadMore = useCallback(async () => {
    if (!nextCursor || loadingMore) return;
    const seq = seqRef.current;
    setLoadingMore(true);
    setLoadMoreError(false);
    try {
      const res = await listAssets({ favorite: true, limit: 120, cursor: nextCursor });
      if (seq !== seqRef.current) return;
      setItems((prev) => {
        const seen = new Set(prev.map((a) => a.id));
        const appended = res.items.filter((a) => !seen.has(a.id));
        return [...prev, ...appended];
      });
      setNextCursor(res.next_cursor);
      setTotalCount(res.total_count);
    } catch (err) {
      if (seq !== seqRef.current) return;
      setLoadMoreError(true);
      setError(errorMessage(err));
    } finally {
      if (seq === seqRef.current) {
        setLoadingMore(false);
      }
    }
  }, [loadingMore, nextCursor]);

  // Unfavourited photos leave the list; favouriting one again puts it back.
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const droppedRef = useRef(new Map<string, DroppedFavorite>());
  const handleAssetUpdated = useCallback(
    (assetId: string, patch: Partial<AssetSummary>) => {
      const result = patchFavoritesList(itemsRef.current, droppedRef.current, assetId, patch);
      if (result === 'reload') {
        void load();
        return;
      }
      if (result.items === itemsRef.current) return;
      itemsRef.current = result.items;
      setItems(result.items);
      if (result.countDelta !== 0) {
        setTotalCount((prev) => Math.max(0, prev + result.countDelta));
      }
    },
    [load],
  );

  // This grid only offers bulk removal from Favorites. A newly added
  // favorite outside this page is handled by the single-photo reload above.
  const removeFromList = useCallback(
    (assetIds: string[]) => {
      const removed = new Set(assetIds);
      const current = itemsRef.current;
      const next = current.filter((a) => !removed.has(a.id));
      const count = current.length - next.length;
      if (!count) return;
      itemsRef.current = next;
      setItems(next);
      setTotalCount((prev) => Math.max(0, prev - count));
      if (!next.length && nextCursor) void load();
    },
    [nextCursor, load],
  );

  return (
    <div>
      <ViewHeader
        title="Favorites"
        subtitle={
          loading && !hasLoadedOnceRef.current
            ? '\u00A0'
            : `${plural(totalCount, 'favorite asset')} in your allowed folders`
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
          Loading favorites…
        </div>
      ) : items.length > 0 ? (
        <JustifiedTimeline
          assets={items}
          hasMore={nextCursor !== null && !loadMoreError}
          loadingMore={loadingMore}
          loadMoreError={loadMoreError}
          onLoadMore={handleLoadMore}
          onAssetUpdated={handleAssetUpdated}
          favoritesOnly
          onAssetsUpdated={removeFromList}
          onAssetsTrashed={removeFromList}
        />
      ) : (
        <EmptyState icon={<Star size={28} strokeWidth={1.3} />} title="No favorite items yet" />
      )}
    </div>
  );
};
