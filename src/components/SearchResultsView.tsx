import React, { useMemo, useState } from 'react';
import { Image as ImageIcon, Play, Search } from 'lucide-react';
import { mediaThumbUrl } from '../lib/api';
import { subscribeAssetPatches } from '../lib/assetPatches';
import { formatDateTime } from '../lib/format';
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
            src={mediaThumbUrl(hit.asset.id)}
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

/** Results per page for a search (matches the server's default page). */
const SEARCH_PAGE_SIZE = 60;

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
  const searchQuery = useAppStore((s) => s.searchQuery);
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

  const refreshResults = React.useCallback(() => {
    // "Similar photos" results are not a text query and cannot be re-run here.
    const st = useAppStore.getState();
    if (st.searchSimilarTo) return;
    // Re-run for everything already loaded, so "Load more" pages aren't lost when a favourite
    // or scan refreshes the results.
    const loaded = st.searchResponse?.items.length ?? 0;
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
  React.useEffect(
    () =>
      subscribeAssetPatches((assetId, patch) => {
        const st = useAppStore.getState();
        if (!st.searchSimilarTo && patchAffectsSearch(st.searchRequest, patch)) {
          refreshResults();
          return;
        }
        const res = st.searchResponse;
        if (!res || !res.items.some((h) => h.asset.id === assetId)) return;
        useAppStore.setState({
          searchResponse: {
            ...res,
            items: res.items.map((h) =>
              h.asset.id === assetId ? { ...h, asset: { ...h.asset, ...patch } } : h,
            ),
          },
        });
      }),
    [refreshResults],
  );

  const hits = searchResponse?.items ?? [];
  const totalCount = searchResponse?.total_count ?? 0;
  const hasMore = hits.length < totalCount;
  const allHitIds = useMemo(
    () => Array.from(new Set(hits.map((h) => h.asset.id))),
    [hits],
  );

  const telemetryText = searchResponse
    ? `${searchResponse.total_count} results · ${formatPlannerMode(searchResponse.planner_mode)} · ${searchResponse.elapsed_ms} ms`
    : null;

  const handleOpenHit = (hit: SearchHit) => {
    openLightbox(hit.asset.id, allHitIds, hit.timestamp_sec ?? null);
  };

  return (
    <div>
      <ViewHeader
        title={searchSimilarTo ? 'Similar photos' : 'Search'}
        subtitle={
          searchSimilarTo
            ? `Photos that look like ${searchSimilarTo}`
            : searchQuery.trim()
              ? `Results for "${searchQuery.trim()}"`
              : 'Filtered hybrid library search'
        }
        actions={
          <>
            {!searchSimilarTo && <SaveSmartAlbumButton />}
            {telemetryText && (
              <span className="search-telemetry-pill" data-testid="search-telemetry-pill">
                {telemetryText}
              </span>
            )}
          </>
        }
      />

      {!searchSimilarTo && <SearchFilterBar />}

      {searchError && (
        <div className="error-banner error-banner-dismissible" role="alert" style={{ marginBottom: 14 }}>
          <span>{searchError}</span>
          <button
            type="button"
            className="button"
            disabled={searchLoading}
            onClick={() => {
              const { searchSimilarAssetId, showSimilar } = useAppStore.getState();
              if (searchSimilarTo && searchSimilarAssetId) {
                void showSimilar(searchSimilarAssetId, searchSimilarTo);
                return;
              }
              void runSearch({ offset: 0 }).catch((err) => notifyError(err, 'Search failed'));
            }}
          >
            Retry
          </button>
        </div>
      )}

      {searchLoading && !searchResponse ? (
        <div className="view-loading" role="status">
          Searching library…
        </div>
      ) : hits.length > 0 ? (
        <>
          <div className={`search-hit-grid${searchLoading ? ' is-refreshing' : ''}`}>
            {hits.map((hit) => (
              <SearchHitCard
                key={`${hit.asset.id}-${hit.timestamp_sec ?? 'photo'}`}
                hit={hit}
                onOpen={handleOpenHit}
              />
            ))}
          </div>
          {hasMore && (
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
                  : `Load More (${hits.length} of ${totalCount.toLocaleString()})`}
              </button>
            </div>
          )}
        </>
      ) : searchError ? null : (
        <EmptyState
          icon={<Search size={28} strokeWidth={1.3} />}
          title="No matching photos or videos"
          description="Try broadening your search terms, switching to Hybrid mode, or clearing active filters."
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
