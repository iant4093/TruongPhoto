import React, { useMemo, useState } from 'react';
import { Image as ImageIcon, Play, Search } from 'lucide-react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { mediaThumbUrl } from '../lib/api';
import { subscribeAssetPatches, subscribeFavoriteBatches } from '../lib/assetPatches';
import { formatDateTime, plural } from '../lib/format';
import { notifyError } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import type { AssetSummary, PlannerMode, SearchHit, SearchRequest } from '../types/api';
import { SearchFilterBar } from './SearchFilterBar';
import { SaveSmartAlbumButton } from './SmartAlbums';
import { EmptyState, ViewHeader } from './ui';

function formatPlannerMode(mode: PlannerMode): string {
  switch (mode) {
    case 'exact_simd':
      return 'Exact SIMD';
    case 'hnsw':
      return 'HNSW';
    case 'sql_only':
      return 'SQL Only';
  }
}

function formatTimestamp(seconds: number): string {
  const totalSec = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${mins}:${String(secs).padStart(2, '0')}`;
}

const SearchHitCard: React.FC<{
  hit: SearchHit;
  onOpen: (hit: SearchHit) => void;
}> = ({ hit, onOpen }) => {
  const [failedAssetId, setFailedAssetId] = useState<string | null>(null);
  const imgFailed = failedAssetId === hit.asset.id;
  const title = hit.asset.title || hit.asset.camera_model || 'Media item';
  const showTimestamp = hit.timestamp_sec != null && hit.timestamp_sec > 0;

  return (
    <button
      type="button"
      className="search-hit-card"
      onClick={() => onOpen(hit)}
      aria-label={`Open ${title}`}
    >
      <div className="search-hit-thumb">
        {!imgFailed ? (
          <img
            src={mediaThumbUrl(hit.asset.id, hit.asset.thumb_v)}
            alt={title}
            loading="lazy"
            decoding="async"
            onError={() => setFailedAssetId(hit.asset.id)}
          />
        ) : (
          <div className="thumbnail-placeholder" role="img" aria-label={title}>
            <ImageIcon size={24} strokeWidth={1.2} />
          </div>
        )}

        {showTimestamp && (
          <span className="search-ts-badge">
            <Play size={10} fill="currentColor" />
            <span>{formatTimestamp(hit.timestamp_sec!)}</span>
          </span>
        )}
      </div>

      <div style={{ padding: '8px 10px 4px' }}>
        <div
          style={{
            fontSize: 12,
            fontWeight: 600,
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
          }}
        >
          {hit.asset.title || formatDateTime(hit.asset.capture_at_ms)}
        </div>
        {hit.asset.title && (
          <div className="view-subtitle" style={{ marginTop: 2, fontSize: 11 }}>
            {formatDateTime(hit.asset.capture_at_ms)}
          </div>
        )}
      </div>

      {hit.match_reasons.length > 0 && (
        <div className="search-reason-badges">
          {hit.match_reasons.map((reason, idx) => (
            <span key={`${reason}-${idx}`} className="search-reason-badge">
              {reason}
            </span>
          ))}
        </div>
      )}

      {hit.ocr_snippet && <div className="search-ocr-snippet">{hit.ocr_snippet}</div>}
    </button>
  );
};

// Keep the keyboard-friendly natural grid for small searches. Large lists
// measure rows as they appear, including multi-line OCR snippets and badges.
function HitGrid({
  hits,
  loading,
  open,
}: {
  hits: SearchHit[];
  loading: boolean;
  open: (hit: SearchHit) => void;
}) {
  const element = React.useRef<HTMLDivElement>(null);
  const [layout, setLayout] = useState({ width: 0, margin: 0 });
  const viewport = React.useCallback(
    () => element.current?.closest<HTMLElement>('.content-viewport') ?? null,
    [],
  );
  React.useLayoutEffect(() => {
    const grid = element.current,
      host = viewport();
    if (!grid || !host || typeof ResizeObserver === 'undefined') return;
    const measure = () => {
      const width = grid.clientWidth;
      const margin = Math.round(
        grid.getBoundingClientRect().top - host.getBoundingClientRect().top + host.scrollTop,
      );
      setLayout((old) => (old.width === width && old.margin === margin ? old : { width, margin }));
    };
    const observer = new ResizeObserver(measure);
    observer.observe(grid);
    observer.observe(host);
    if (grid.parentElement) observer.observe(grid.parentElement);
    measure();
    return () => observer.disconnect();
  }, [viewport]);
  const columns = Math.max(
    1,
    Math.floor((layout.width + 14) / ((window.innerWidth < 760 ? 156 : 210) + 14)),
  );
  const virtual = layout.width > 0 && hits.length > 180;
  const rows = useVirtualizer({
    count: virtual ? Math.ceil(hits.length / columns) : 0,
    getScrollElement: viewport,
    estimateSize: () => Math.ceil((layout.width / columns) * 0.75) + 110,
    overscan: 4,
    scrollMargin: layout.margin,
    enabled: virtual,
  });
  React.useLayoutEffect(() => {
    rows.measure();
  }, [rows, columns, layout.width]);
  const card = (hit: SearchHit) => <SearchHitCard key={hit.asset.id} hit={hit} onOpen={open} />;
  const className = `search-hit-grid${loading ? ' is-refreshing' : ''}`;
  return (
    <div
      ref={element}
      style={virtual ? { position: 'relative', height: rows.getTotalSize() } : undefined}
    >
      {virtual ? (
        rows.getVirtualItems().map((row) => (
          <div
            key={row.key}
            className={className}
            ref={rows.measureElement}
            data-index={row.index}
            style={{
              position: 'absolute',
              top: 0,
              left: 0,
              width: '100%',
              paddingBottom: 14,
              gridTemplateColumns: `repeat(${columns},minmax(0,1fr))`,
              transform: `translateY(${row.start - layout.margin}px)`,
            }}
          >
            {hits.slice(row.index * columns, (row.index + 1) * columns).map(card)}
          </div>
        ))
      ) : (
        <div className={className}>{hits.map(card)}</div>
      )}
    </div>
  );
}

/** Results per page for a search (matches the server's default page). */
const SEARCH_PAGE_SIZE = 60;
/** The viewer loads the next page of results this many photos before the end. */
const VIEWER_LOAD_MORE_THRESHOLD = 3;

/** Whether an edit made in the viewer can change which photos match this search. */
export function patchAffectsSearch(req: SearchRequest, patch: Partial<AssetSummary>): boolean {
  if ('is_favorite' in patch && req.favorite != null) return true;
  if (('geo_city' in patch || 'geo_country' in patch) && (req.geo_query || req.exclude_geo_query)) {
    return true;
  }
  // A text query can match titles.
  return 'title' in patch && Boolean(req.query?.trim());
}

export const SearchResultsView: React.FC = () => {
  const searchQuery = useAppStore((s) => s.searchRequest.query ?? '');
  const pageFailure = useAppStore((s) => s.searchPageFailure);
  const searchResponse = useAppStore((s) => s.searchResponse);
  const searchLoading = useAppStore((s) => s.searchLoading);
  const searchLoadingMore = useAppStore((s) => s.searchLoadingMore);
  const searchError = useAppStore((s) => s.searchError);
  const searchSimilarTo = useAppStore((s) => s.searchSimilarTo);
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const runSearch = useAppStore((s) => s.runSearch);
  const loadMoreSearch = useAppStore((s) => s.loadMoreSearch);
  const clearSearch = useAppStore((s) => s.clearSearch);
  const openLightbox = useAppStore((s) => s.openLightbox);

  const [stale, setStale] = useState(false);
  const refreshResults = React.useCallback(() => {
    // "Similar photos" results are not a text query and cannot be re-run here.
    const st = useAppStore.getState();
    if (st.searchSimilarTo || !st.searchActive) return;
    if (st.searchLoading || st.searchLoadingMore) {
      // Do not keep cancelling a slow search while a scan is sending updates.
      setStale(true);
      return;
    }
    // Re-run for everything already loaded, so "Load more" pages aren't lost when a favourite
    // or scan refreshes the results.
    const loaded = st.searchResponse?.items.length ?? 0;
    if (loaded > 500) {
      setStale(true);
      return;
    }
    const refreshLimit = Math.min(Math.max(SEARCH_PAGE_SIZE, loaded), 500);
    // The search that is showing, not text half-typed in the search box since.
    void runSearch(
      { offset: 0, limit: refreshLimit, query: st.searchRequest.query ?? '' },
      { keepInput: true },
    )
      .catch(() => {})
      .finally(() => {
        // Back to the normal page size (unless a newer search already set its own), so later
        // searches and "Load more" stay small.
        useAppStore.setState((st) =>
          st.searchRequest.limit === refreshLimit
            ? { searchRequest: { ...st.searchRequest, limit: SEARCH_PAGE_SIZE } }
            : {},
        );
      });
  }, [runSearch]);

  const initialRevisionRef = React.useRef(libraryRevision);
  React.useEffect(() => {
    if (libraryRevision === initialRevisionRef.current) return;
    initialRevisionRef.current = libraryRevision;
    refreshResults();
  }, [libraryRevision, refreshResults]);

  // Edits made in the viewer: re-run the search when they can change which photos match its
  // filters (a favourite under the favourites filter), otherwise update the tiles in place.
  React.useEffect(() => {
    const apply = (
      includes: (id: string) => boolean,
      patch: Partial<AssetSummary>,
      optimistic = false,
    ) => {
      const st = useAppStore.getState();
      if (!optimistic && !st.searchSimilarTo && patchAffectsSearch(st.searchRequest, patch)) {
        refreshResults();
        return;
      }
      const res = st.searchResponse;
      if (!res || !res.items.some((h) => includes(h.asset.id))) return;
      useAppStore.setState({
        searchResponse: {
          ...res,
          items: res.items.map((h) =>
            includes(h.asset.id) ? { ...h, asset: { ...h.asset, ...patch } } : h,
          ),
        },
      });
    };
    const stop = subscribeAssetPatches((assetId, patch, optimistic) =>
      apply((id) => id === assetId, patch, optimistic),
    );
    const stopBatches = subscribeFavoriteBatches((ids, favorite) => {
      const changed = new Set(ids);
      apply((id) => changed.has(id), { is_favorite: favorite });
    });
    return () => {
      stop();
      stopBatches();
    };
  }, [refreshResults]);

  React.useEffect(() => {
    if (searchLoading) setStale(false);
  }, [searchLoading]);
  const hits = useMemo(() => searchResponse?.items ?? [], [searchResponse]);
  const totalCount = searchResponse?.total_count ?? 0;
  const hasMore =
    searchResponse?.next_cursor === undefined
      ? hits.length < totalCount
      : !!searchResponse.next_cursor;
  const allHitIds = useMemo(() => Array.from(new Set(hits.map((h) => h.asset.id))), [hits]);

  const resultCount = searchResponse?.partial
    ? `${totalCount.toLocaleString()}+ results`
    : plural(totalCount, 'result');
  const searchDetails = searchResponse
    ? `${formatPlannerMode(searchResponse.planner_mode)} · ${searchResponse.elapsed_ms} ms`
    : null;

  // The list the viewer was opened with from these results, so Next can go past the loaded page.
  const viewerIdsRef = React.useRef<string[] | null>(null);
  // The last "photo:results loaded" at which the viewer asked for the next page.
  const lastLoadAttemptRef = React.useRef<string | null>(null);
  const handleOpenHit = (hit: SearchHit) => {
    viewerIdsRef.current = allHitIds;
    openLightbox(hit.asset.id, allHitIds, hit.timestamp_sec ?? null);
  };
  const viewerShowsResults = React.useCallback((ids: string[]) => {
    const given = viewerIdsRef.current;
    if (!given) return false;
    if (ids === given) return true;
    // Photos trashed in the viewer leave it with a shorter copy of the list.
    if (ids.length >= given.length) return false;
    const givenSet = new Set(given);
    return ids.every((id) => givenSet.has(id));
  }, []);
  React.useEffect(
    () =>
      useAppStore.subscribe((state, prev) => {
        if (state.lightboxAssetId === null && prev.lightboxAssetId !== null) {
          viewerIdsRef.current = null;
        }
      }),
    [],
  );
  // More results loaded while the viewer is open from here: add them to the viewer's list.
  React.useEffect(() => {
    const state = useAppStore.getState();
    if (state.lightboxAssetId === null || !viewerShowsResults(state.lightboxAssetIds)) return;
    const have = new Set(state.lightboxAssetIds);
    let firstNew = allHitIds.length;
    while (firstNew > 0 && !have.has(allHitIds[firstNew - 1])) firstNew -= 1;
    // Nothing new at the end, or a different list altogether: leave the viewer be.
    if (firstNew === allHitIds.length || firstNew === 0) return;
    const next = [...state.lightboxAssetIds, ...allHitIds.slice(firstNew)];
    viewerIdsRef.current = next;
    useAppStore.setState({ lightboxAssetIds: next });
  }, [allHitIds, viewerShowsResults]);
  // Load the next page when the viewer gets within a few photos of the end of the results.
  // A page that fails or adds nothing is asked for again only after the next step in the
  // viewer, so a lost connection never turns into a request loop.
  const loadedCount = allHitIds.length;
  React.useEffect(() => {
    if (!hasMore || searchLoading || searchLoadingMore || pageFailure === 'expired') return;
    const check = (state: ReturnType<typeof useAppStore.getState>) => {
      const currentId = state.lightboxAssetId;
      if (currentId === null || !viewerShowsResults(state.lightboxAssetIds)) return false;
      const ids = state.lightboxAssetIds;
      const idx = ids.lastIndexOf(currentId);
      if (idx >= 0 && idx >= ids.length - 1 - VIEWER_LOAD_MORE_THRESHOLD) {
        const attempt = `${currentId}:${loadedCount}`;
        if (lastLoadAttemptRef.current === attempt) return false;
        lastLoadAttemptRef.current = attempt;
        void loadMoreSearch().catch(() => {});
        return true;
      }
      return false;
    };
    if (check(useAppStore.getState())) return;
    let requested = false;
    return useAppStore.subscribe((state, prev) => {
      if (requested || state.lightboxAssetId === prev.lightboxAssetId) return;
      requested = check(state);
    });
  }, [
    hasMore,
    loadMoreSearch,
    loadedCount,
    pageFailure,
    searchLoading,
    searchLoadingMore,
    viewerShowsResults,
  ]);

  return (
    <div>
      <ViewHeader
        title={searchSimilarTo ? 'Similar photos' : 'Search'}
        subtitle={
          searchSimilarTo
            ? `Photos that look like ${searchSimilarTo}`
            : searchQuery.trim()
              ? `Results for "${searchQuery.trim()}"`
              : 'Browse results from your library'
        }
        actions={
          <>
            {!searchSimilarTo && <SaveSmartAlbumButton />}
            {searchDetails && (
              <span
                className="search-telemetry-pill"
                data-testid="search-telemetry-pill"
                title={searchDetails}
              >
                <span>
                  {resultCount}
                  <span className="search-timing"> · {searchDetails}</span>
                </span>
              </span>
            )}
          </>
        }
      />

      {!searchSimilarTo && <SearchFilterBar />}
      {hits.length > 0 && (
        <details className="search-explanation">
          <summary>Why these results?</summary>
          <p>
            {searchSimilarTo
              ? 'Similar photos are ranked by visual likeness. Other versions in the same stack are excluded.'
              : 'Your filters narrow the library first. Metadata matches saved photo information, OCR matches words in the image, and Semantic compares the image with your query.'}{' '}
            Visual similarity scores help rank matches. They do not measure certainty.
          </p>
        </details>
      )}

      {searchError && (
        <div
          className="error-banner error-banner-dismissible"
          role="alert"
          style={{ marginBottom: 14 }}
        >
          <span>{searchError}</span>
          <button
            type="button"
            className="button"
            disabled={searchLoading || searchLoadingMore}
            onClick={() => {
              const { searchSimilarAssetId, showSimilar } = useAppStore.getState();
              if (searchSimilarTo && searchSimilarAssetId) {
                void showSimilar(searchSimilarAssetId, searchSimilarTo);
                return;
              }
              if (pageFailure === 'retry') {
                void loadMoreSearch().catch(() => {});
                return;
              }
              void runSearch({ offset: 0, query: searchQuery }, { keepInput: true }).catch(
                () => {},
              );
            }}
          >
            {pageFailure === 'expired' ? 'Refresh results' : 'Retry'}
          </button>
        </div>
      )}

      {searchLoading && !searchResponse ? (
        <div className="view-loading" role="status">
          Searching library…
        </div>
      ) : hits.length > 0 ? (
        <>
          {stale && !pageFailure && !searchLoading && !searchLoadingMore && (
            <div role="status" className="row">
              The library changed.{' '}
              <button
                type="button"
                className="button"
                onClick={() =>
                  void runSearch(
                    { offset: 0, query: useAppStore.getState().searchRequest.query ?? '' },
                    { keepInput: true },
                  ).catch(() => {})
                }
              >
                Refresh results
              </button>
            </div>
          )}
          <HitGrid hits={hits} loading={searchLoading} open={handleOpenHit} />
          {searchResponse?.partial && !hasMore && (
            <p className="view-subtitle">
              Showing the highest-ranked matches. Narrow the search to see more.
            </p>
          )}
          {hasMore && pageFailure !== 'expired' && (
            <div style={{ display: 'flex', justifyContent: 'center', marginTop: 18 }}>
              <button
                type="button"
                className="button"
                disabled={searchLoading || searchLoadingMore}
                onClick={() =>
                  void loadMoreSearch().catch((err) =>
                    notifyError(err, 'Could not load more search results'),
                  )
                }
              >
                {searchLoadingMore
                  ? 'Loading more…'
                  : searchResponse?.partial
                    ? `Load More (${hits.length.toLocaleString()} shown)`
                    : `Load More (${hits.length} of ${totalCount.toLocaleString()})`}
              </button>
            </div>
          )}
        </>
      ) : searchError ? null : (
        <EmptyState
          icon={<Search size={28} strokeWidth={1.3} />}
          title="No matching photos or videos"
          description="Try other words or clear the filters."
          actions={
            <button type="button" className="button" onClick={clearSearch}>
              Clear Search
            </button>
          }
        />
      )}
    </div>
  );
};
