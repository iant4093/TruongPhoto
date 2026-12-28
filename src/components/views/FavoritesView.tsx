import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Star } from 'lucide-react';
import { listAssets } from '../../lib/api';
import {
  patchFavoritesList,
  subscribeAssetPatches,
  subscribeFavoriteBatches,
  type DroppedFavorite,
} from '../../lib/assetPatches';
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
  const fetching = useRef(false);
  const hasLoadedOnceRef = useRef(false);
  const droppedRef = useRef(new Map<string, DroppedFavorite>());
  const request = useRef<AbortController | null>(null);

  const load = useCallback(async () => {
    fetching.current = true;
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    if (!hasLoadedOnceRef.current) {
      setLoading(true);
    }
    setLoadingMore(false);
    setError(null);
    setLoadMoreError(false);
    try {
      const res = await listAssets({ favorite: true, limit: 120 }, controller.signal);
      if (controller.signal.aborted) return;
      hasLoadedOnceRef.current = true;
      droppedRef.current.clear();
      setItems(res.items);
      setNextCursor(res.next_cursor);
      setTotalCount(res.total_count);
    } catch (err) {
      if (controller.signal.aborted) return;
      setError(errorMessage(err));
    } finally {
      if (!controller.signal.aborted) {
        fetching.current = false;
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void load();
    return () => {
      request.current?.abort();
    };
  }, [load, libraryRevision]);

  const handleLoadMore = useCallback(async () => {
    const controller = request.current;
    if (!nextCursor || loadingMore || fetching.current || !controller || controller.signal.aborted)
      return;
    fetching.current = true;
    setLoadingMore(true);
    setError(null);
    setLoadMoreError(false);
    try {
      const res = await listAssets(
        { favorite: true, limit: 120, cursor: nextCursor },
        controller.signal,
      );
      if (controller.signal.aborted) return;
      setItems((prev) => {
        const seen = new Set(prev.map((a) => a.id));
        const appended = res.items.filter((a) => !seen.has(a.id));
        return [...prev, ...appended];
      });
      setNextCursor(res.next_cursor === nextCursor ? null : res.next_cursor);
      setTotalCount(res.total_count);
    } catch (err) {
      if (controller.signal.aborted) return;
      setLoadMoreError(true);
      setError(errorMessage(err));
    } finally {
      if (!controller.signal.aborted) {
        fetching.current = false;
        setLoadingMore(false);
      }
    }
  }, [loadingMore, nextCursor]);

  // Unfavourited photos leave the list; favouriting one again puts it back.
  const itemsRef = useRef(items);
  itemsRef.current = items;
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
  useEffect(() => {
    if (items.length) return;
    const stop = subscribeAssetPatches(handleAssetUpdated);
    const stopBatches = subscribeFavoriteBatches((_ids, favorite) => {
      if (favorite || fetching.current) void load();
    });
    return () => {
      stop();
      stopBatches();
    };
  }, [items.length, load, handleAssetUpdated]);

  // Additions from a previous view need a fresh sorted page. A removal
  // from this selection can be applied directly to the visible list.
  const updateFavorites = useCallback(
    (assetIds: string[], patch?: Partial<AssetSummary>) => {
      if (patch?.is_favorite || fetching.current) {
        void load();
        return;
      }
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
          <button
            type="button"
            className="button"
            onClick={() => void (loadMoreError ? handleLoadMore() : load())}
          >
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
          onAssetsUpdated={updateFavorites}
          onAssetsTrashed={updateFavorites}
        />
      ) : (
        <EmptyState icon={<Star size={28} strokeWidth={1.3} />} title="No favorite items yet" />
      )}
    </div>
  );
};
