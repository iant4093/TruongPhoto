import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  Check,
  Download,
  Eye,
  FolderOutput,
  FolderPlus,
  StarOff,
  Info,
  Layers,
  Star,
  Trash2,
  X,
} from 'lucide-react';
import {
  addAlbumAssets,
  createStack,
  listAlbums,
  mediaThumbUrl,
  trashAssets,
  triggerAssetDownload,
} from '../lib/api';
import {
  computeJustifiedRows,
  layoutRowTiles,
  sameLayoutGeometry,
  type JustifiedRow,
} from '../lib/justifiedLayout';
import { timelineTile, type GridSource, type TimelineIndex } from '../lib/timelineIndex';
import { thumbHashDataUrl } from '../lib/thumbhash';
import { saveFavoriteSelection, togglePhotoFavorite } from '../lib/favoriteEdits';
import { profileGeneration } from '../lib/profileCache';
import { canExportToFolder, exportPhotosToFolder } from '../lib/exportPhotos';
import { plural } from '../lib/format';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { notifyTrashed, trashedTiles } from '../lib/trashFeedback';
import { notifyError, notifySuccess } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';
import type { AlbumSummary, AssetSummary } from '../types/api';
import { openContextMenu } from './PhotoMenu';
import { setViewerThumbHint } from './lightbox/lightboxCache';
import {
  noteAssetsTrashed,
  subscribeAssetPatches,
  subscribeFavoriteBatches,
  subscribeAssetsTrashed,
} from '../lib/assetPatches';

const HEADER_ROW_HEIGHT = 42;
const ROW_GAP = 4;
/** Width changes from dragging a window edge are applied once they settle for this long. */
const RESIZE_DEBOUNCE_MS = 150;
/** The viewer asks the grid for its next page when it is this many photos from the end. */
const VIEWER_LOAD_MORE_THRESHOLD = 3;

/**
 * Stable ref callback that drops a thumbnail's `src` when its tile unmounts (scrolled out of the
 * virtual window or view changed). Browsers keep detached image requests running otherwise, and
 * with only ~6 HTTP/1.1 connections per host those stale requests delay visible thumbnails and
 * every other API call (status, settings, QR code).
 */
function releaseThumbOnUnmount(img: HTMLImageElement | null): (() => void) | undefined {
  if (!img) return undefined;
  return () => {
    if (!img.complete) img.removeAttribute('src');
  };
}

const SCROLL_DATE_FORMATTER = new Intl.DateTimeFormat(undefined, {
  month: 'long',
  year: 'numeric',
});
/** How long the floating scroll date stays visible after scrolling stops. */
const SCROLL_DATE_LINGER_MS = 900;
/**
 * Scroll speed (px per ms) above which tiles flying past do not request thumbnails. Only
 * scrollbar drags and jumps go this fast; wheel/trackpad scrolling (even fast) keeps loading.
 */
const FLING_SPEED_PX_PER_MS = 25;
/** Rows rendered beyond the viewport so thumbnails are already loading before they scroll in. */
const ROW_OVERSCAN = 6;
/** Thumbnails start loading this long after a fast scroll settles. */
const FLING_SETTLE_MS = 150;
/** Tiles remembered as having started their thumbnail before the list is trimmed to those shown. */
const REQUESTED_THUMBS_CAP = 3000;

/** "Month Year" for the floating scroll date, formatted once per month. */
const monthLabelCache = new Map<number, string>();
function monthLabel(year: number, month: number): string {
  if (year <= 0 || month <= 0) return 'Unknown Date';
  const key = year * 100 + month;
  let label = monthLabelCache.get(key);
  if (label === undefined) {
    label = SCROLL_DATE_FORMATTER.format(new Date(year, month - 1, 1));
    monthLabelCache.set(key, label);
  }
  return label;
}

/** CSS colour for a tile placeholder from its average thumbnail colour (`0xRRGGBB`). */
function placeholderColor(rgb: number | null | undefined): string | undefined {
  if (rgb === null || rgb === undefined || rgb < 0 || rgb > 0xffffff) return undefined;
  return `#${rgb.toString(16).padStart(6, '0')}`;
}

/**
 * Blurred ThumbHash preview behind a tile, also while flinging past tiles: it is decoded in well
 * under a tenth of a millisecond, so fast scrolling shows blurred photos instead of empty tiles.
 */
function placeholderImageStyle(hash: string | null | undefined): React.CSSProperties {
  if (!hash) return {};
  const url = thumbHashDataUrl(hash);
  return url ? { backgroundImage: `url(${url})`, backgroundSize: '100% 100%' } : {};
}

function formatVideoDuration(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms) || ms < 0) return 'VIDEO';
  const totalSec = Math.max(0, Math.round(ms / 1000));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${mins}:${String(secs).padStart(2, '0')}`;
}

function getTilePill(asset: AssetSummary): string | null {
  const stackCount = asset.stack_count ?? 1;
  if (stackCount > 1) {
    if (asset.stack_has_edited && asset.stack_has_raw) {
      return stackCount > 2 ? `EDITED · ${stackCount}` : 'EDITED+RAW';
    }
    if (asset.stack_has_edited) {
      return `EDITED · ${stackCount}`;
    }
    if (asset.stack_has_raw) {
      return stackCount > 2 ? `RAW+JPG · ${stackCount}` : 'RAW+JPG';
    }
    return `${stackCount} VERSIONS`;
  }
  switch (asset.kind) {
    case 'raw_jpg_stack':
      return 'RAW+JPG';
    case 'live_photo':
      return 'LIVE';
    case 'motion_photo':
      return 'MOTION';
    case 'video':
      return formatVideoDuration(asset.duration_ms);
    default:
      return null;
  }
}

/** Tile event handlers; stable across renders (they read the grid's latest state). */
interface TileHandlers {
  thumbSrc: (asset: AssetSummary, flinging: boolean) => string | undefined;
  touchStart: (e: React.TouchEvent<HTMLButtonElement>, asset: AssetSummary) => void;
  touchMove: (e: React.TouchEvent<HTMLButtonElement>) => void;
  touchEnd: () => void;
  click: (e: React.MouseEvent<HTMLButtonElement>, asset: AssetSummary) => void;
  contextMenu: (
    e: React.MouseEvent<HTMLDivElement>,
    asset: AssetSummary,
    isSelected: boolean,
  ) => void;
  toggleSelect: (e: React.MouseEvent<HTMLButtonElement>, asset: AssetSummary) => void;
  toggleFavorite: (e: React.MouseEvent<HTMLButtonElement>, asset: AssetSummary) => void;
}

interface TimelineTileProps {
  source: AssetSummary | TimelineIndex;
  index: number;
  width: number;
  height: number;
  isSelected: boolean;
  flinging: boolean;
  /** Tiles can be selected (select button, long press, modifier clicks). */
  selectable: boolean;
  canMutate: boolean;
  handlers: TileHandlers;
}

/** One photo in the grid; re-renders only when its own props change. */
const TimelineTile = React.memo(function TimelineTile({
  source,
  index,
  width,
  height,
  isSelected,
  flinging,
  selectable,
  canMutate,
  handlers,
}: TimelineTileProps) {
  const asset = useMemo(
    () => ('layout' in source ? timelineTile(source, index) : source),
    [source, index],
  );
  const pill = getTilePill(asset);
  return (
    <div
      className={`timeline-tile${isSelected ? ' is-selected' : ''}`}
      style={{
        width,
        height,
        backgroundColor: placeholderColor(asset.placeholder_rgb),
        ...placeholderImageStyle(asset.placeholder_hash),
      }}
      onContextMenu={(e) => handlers.contextMenu(e, asset, isSelected)}
    >
      <button
        className="tile-open"
        type="button"
        aria-label={asset.title || `${asset.kind.replaceAll('_', ' ')} ${index + 1}`}
        aria-description={pill ?? undefined}
        onTouchStart={(e) => handlers.touchStart(e, asset)}
        onTouchMove={handlers.touchMove}
        onTouchEnd={handlers.touchEnd}
        onTouchCancel={handlers.touchEnd}
        onClick={(e) => handlers.click(e, asset)}
      >
        <img
          ref={releaseThumbOnUnmount}
          src={handlers.thumbSrc(asset, flinging)}
          // The tile itself is labelled; an empty alt keeps the browser from drawing
          // "photo thumbnail" text while the image is still loading during fast scrolls.
          alt=""
          loading="lazy"
          decoding="async"
          draggable={false}
          onLoad={(e) => {
            e.currentTarget.style.opacity = '1';
          }}
          onError={(e) => {
            e.currentTarget.style.opacity = '0';
          }}
        />
      </button>
      {selectable && (
        <button
          type="button"
          className={`tile-select-btn${isSelected ? ' is-selected' : ''}`}
          aria-label={isSelected ? 'Deselect item' : 'Select item'}
          aria-pressed={isSelected}
          onClick={(e) => handlers.toggleSelect(e, asset)}
        >
          {isSelected && <Check size={12} strokeWidth={2.5} />}
        </button>
      )}

      {(canMutate || asset.is_favorite) && (
        <button
          type="button"
          className={`tile-fav-btn${asset.is_favorite ? ' is-favorite' : ''}`}
          aria-label={asset.is_favorite ? 'Unfavorite' : 'Favorite'}
          aria-pressed={asset.is_favorite}
          disabled={!canMutate}
          onClick={(e) => handlers.toggleFavorite(e, asset)}
        >
          <Star size={13} fill={asset.is_favorite ? 'currentColor' : 'none'} />
        </button>
      )}

      {pill && <span className="tile-pill">{pill}</span>}
    </div>
  );
});

export interface GridBookmark {
  top: number;
  anchor: { assetId: string; delta: number } | null;
}

export interface JustifiedTimelineProps {
  assets: GridSource;
  /** Tiles stand for whole stacks (the main timeline), so trashing one trashes every version. */
  stacksCollapsed?: boolean;
  hasMore?: boolean;
  loadingMore?: boolean;
  loadMoreError?: boolean;
  onLoadMore?: () => void;
  onAssetUpdated?: (assetId: string, patch: Partial<AssetSummary>) => void;
  /** The same patch for several photos at once (bulk favourite); falls back to `onAssetUpdated`. */
  onAssetsUpdated?: (assetIds: string[], patch: Partial<AssetSummary>) => void;
  onAssetsTrashed?: (assetIds: string[]) => void;
  extraBulkActions?: (selectedIds: string[], clearSelection: () => void) => React.ReactNode;
  /** Shows a floating "Month Year" label while the user scrolls (full-library timelines). */
  showScrollDate?: boolean;
  /**
   * Which list is shown (a filter). When it changes the view goes back to the top instead of
   * keeping the old scroll position; reloads of the same list keep the photo on screen.
   */
  scrollResetKey?: string | null;
  /** In a favorites-only grid the useful bulk action is to remove stars. */
  favoritesOnly?: boolean;
  /** Small, view-owned bookmark kept across navigation. */
  bookmark?: GridBookmark;
}

export const JustifiedTimeline: React.FC<JustifiedTimelineProps> = ({
  assets,
  hasMore = false,
  loadingMore = false,
  loadMoreError = false,
  onLoadMore,
  onAssetUpdated,
  onAssetsUpdated,
  onAssetsTrashed,
  extraBulkActions,
  showScrollDate = false,
  stacksCollapsed = false,
  scrollResetKey = null,
  favoritesOnly = false,
  bookmark,
}) => {
  const user = useAppStore((s) => s.user);
  const openLightbox = useAppStore((s) => s.openLightbox);
  const selectAsset = useAppStore((s) => s.selectAsset);
  const setInspectorOpen = useAppStore((s) => s.setInspectorOpen);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);

  const canMutate = user?.role === 'admin' || user?.role === 'contributor';

  const containerRef = useRef<HTMLDivElement | null>(null);
  const [containerWidth, setContainerWidth] = useState<number>(0);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set());
  // The photo last clicked, by id: positions shift after Trash, "Load more" or a reload.
  const lastSelectedIdRef = useRef<string | null>(null);

  const [albumPickerOpen, setAlbumPickerOpen] = useState(false);
  const [albums, setAlbums] = useState<AlbumSummary[]>([]);
  const [loadingAlbums, setLoadingAlbums] = useState(false);
  const [bulkBusy, setBulkBusy] = useState(false);
  const [favoriteProgress, setFavoriteProgress] = useState<{ done: number; total: number } | null>(
    null,
  );

  // Wait for the real width before laying out a large library. A hidden grid or jsdom may report 0.
  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const updateWidth = (rawWidth: number) => {
      if (Number.isFinite(rawWidth) && rawWidth > 0) {
        setContainerWidth(Math.round(rawWidth));
      }
    };

    updateWidth(el.clientWidth || 960);

    if (typeof ResizeObserver === 'undefined') return;
    // Dragging a window edge fires every frame; relayout once the width settles.
    let resizeTimer: number | null = null;
    const observer = new ResizeObserver((entries) => {
      const entry = entries[0];
      const measured = entry ? entry.contentRect.width : el.clientWidth;
      if (resizeTimer !== null) window.clearTimeout(resizeTimer);
      resizeTimer = window.setTimeout(() => {
        resizeTimer = null;
        updateWidth(measured);
      }, RESIZE_DEBOUNCE_MS);
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
      if (resizeTimer !== null) window.clearTimeout(resizeTimer);
    };
  }, []);

  const targetRowHeight = containerWidth < 768 ? 130 : 210;
  // ResizeObserver contentRect.width already excludes .justified-timeline's right padding.
  const effectiveGridWidth = containerWidth > 0 ? Math.max(240, containerWidth) : 0;

  // Rows and the id list depend only on which photos are shown, their dates and shapes: a
  // favourite or title change keeps them (tiles read the current photo by index), so it does not
  // lay out the whole library again.
  const geometryRef = useRef<{
    assets: GridSource;
    width: number;
    rowHeight: number;
    rows: JustifiedRow[];
    ids: string[];
  } | null>(null);
  const geometry = useMemo(() => {
    const prev = geometryRef.current;
    const sameTiles = prev !== null && sameLayoutGeometry(prev.assets, assets);
    if (sameTiles) {
      // Compare later lists with this one, so the old list is not kept alive.
      prev.assets = assets;
      if (prev.width === effectiveGridWidth && prev.rowHeight === targetRowHeight) return prev;
    }
    const next = {
      assets,
      width: effectiveGridWidth,
      rowHeight: targetRowHeight,
      rows: computeJustifiedRows(assets, effectiveGridWidth, targetRowHeight, ROW_GAP),
      ids: sameTiles ? prev.ids : Array.isArray(assets) ? assets.map((a) => a.id) : assets.ids,
    };
    geometryRef.current = next;
    return next;
  }, [assets, effectiveGridWidth, targetRowHeight]);
  const rows = geometry.rows;
  const allAssetIds = geometry.ids;

  // Prune selections that are no longer present in the loaded assets list.
  useEffect(() => {
    setSelectedIds((prev) => {
      if (prev.size === 0) return prev;
      const assetSet = new Set(allAssetIds);
      let changed = false;
      const next = new Set<string>();
      for (const id of prev) {
        if (assetSet.has(id)) next.add(id);
        else changed = true;
      }
      return changed ? next : prev;
    });
  }, [allAssetIds]);

  // A favourite or new title set in the viewer updates this grid's tile in place. A new
  // favourite outside the grid is passed on too: a favourites-only list adds it back.
  const idsRef = useRef(allAssetIds);
  idsRef.current = allAssetIds;
  useEffect(() => {
    if (!onAssetUpdated) return;
    return subscribeAssetPatches((assetId, patch) => {
      if (patch.is_favorite === true || idsRef.current.includes(assetId)) {
        onAssetUpdated(assetId, patch);
      }
    });
  }, [onAssetUpdated]);

  useEffect(
    () =>
      subscribeFavoriteBatches((ids, favorite) => {
        const patch = { is_favorite: favorite };
        if (onAssetsUpdated) onAssetsUpdated(ids, patch);
        else if (onAssetUpdated) for (const id of ids) onAssetUpdated(id, patch);
      }),
    [onAssetUpdated, onAssetsUpdated],
  );

  // The id list this grid last gave the viewer, so the viewer can follow "load more" pages.
  const viewerIdsRef = useRef<string[] | null>(null);
  const viewerShowsThisGrid = useCallback((ids: string[]): boolean => {
    const given = viewerIdsRef.current;
    if (!given) return false;
    if (ids === given) return true;
    // Photos trashed in the viewer leave it with a shorter copy of this grid's list.
    if (ids.length >= given.length) return false;
    const givenSet = new Set(given);
    if (!ids.every((id) => givenSet.has(id))) return false;
    viewerIdsRef.current = ids;
    return true;
  }, []);
  // Photos trashed in the viewer leave this grid's list in place, without a library reload.
  const onAssetsTrashedRef = useRef(onAssetsTrashed);
  onAssetsTrashedRef.current = onAssetsTrashed;
  useEffect(
    () =>
      subscribeAssetsTrashed((ids) => {
        const onTrashed = onAssetsTrashedRef.current;
        if (!onTrashed) return false;
        const state = useAppStore.getState();
        const viewerFromHere =
          state.lightboxAssetId !== null && viewerShowsThisGrid(state.lightboxAssetIds);
        const given = idsRef.current;
        const visible = ids.length > 8 ? new Set(given) : null;
        const shown = ids.filter((id) => (visible ? visible.has(id) : given.includes(id)));
        if (shown.length > 0) onTrashed(shown);
        return viewerFromHere;
      }),
    [viewerShowsThisGrid],
  );
  useEffect(
    () =>
      useAppStore.subscribe((state, prev) => {
        if (state.lightboxAssetId === null && prev.lightboxAssetId !== null) {
          viewerIdsRef.current = null;
        }
      }),
    [],
  );
  const openViewer = useCallback(
    (asset: AssetSummary) => {
      viewerIdsRef.current = allAssetIds;
      // The viewer starts from the thumbnail this grid already shows, so its first frame is
      // the photo at full size instead of an empty frame while another copy downloads.
      setViewerThumbHint(asset.id, mediaThumbUrl(asset.id, asset.thumb_v));
      openLightbox(asset.id, allAssetIds);
    },
    [allAssetIds, openLightbox],
  );
  // When the grid loads another page while the viewer is open from it, add those photos to the
  // viewer's list so Next keeps going past the end of the first page.
  useEffect(() => {
    const state = useAppStore.getState();
    if (state.lightboxAssetId === null || !viewerShowsThisGrid(state.lightboxAssetIds)) return;
    if (
      allAssetIds === state.lightboxAssetIds ||
      allAssetIds.length === 0 ||
      state.lightboxAssetIds.includes(allAssetIds[allAssetIds.length - 1])
    )
      return;
    const have = new Set(state.lightboxAssetIds);
    let firstNew = allAssetIds.length;
    while (firstNew > 0 && !have.has(allAssetIds[firstNew - 1])) firstNew -= 1;
    // Nothing new at the end, or a different list altogether (no overlap): leave the viewer be.
    if (firstNew === allAssetIds.length || firstNew === 0) return;
    const next = [...state.lightboxAssetIds, ...allAssetIds.slice(firstNew)];
    viewerIdsRef.current = next;
    useAppStore.setState({ lightboxAssetIds: next });
  }, [allAssetIds, viewerShowsThisGrid]);
  // Load the next page when the viewer gets within a few photos of the end of this grid's list.
  useEffect(() => {
    if (!onLoadMore || !hasMore || loadingMore) return;
    const check = (state: ReturnType<typeof useAppStore.getState>) => {
      const currentId = state.lightboxAssetId;
      if (currentId === null || !viewerShowsThisGrid(state.lightboxAssetIds)) return false;
      const ids = state.lightboxAssetIds;
      const idx = ids.lastIndexOf(currentId);
      if (idx >= 0 && idx >= ids.length - 1 - VIEWER_LOAD_MORE_THRESHOLD) {
        onLoadMore();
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
  }, [hasMore, loadingMore, onLoadMore, viewerShowsThisGrid]);

  const getScrollElement = useCallback((): HTMLElement | null => {
    const el = containerRef.current;
    if (!el) return null;
    const viewport = el.closest('.content-viewport');
    return (viewport as HTMLElement | null) ?? el;
  }, []);

  // Distance from the top of the scroll area to the timeline (headers, "On this day" strip), so
  // the virtualizer's visible range and the floating date match what is actually on screen.
  const [scrollMargin, setScrollMargin] = useState(0);
  useLayoutEffect(() => {
    const el = containerRef.current;
    const scroller = getScrollElement();
    if (!el || !scroller || scroller === el) return;
    const measure = () => {
      const offset =
        el.getBoundingClientRect().top - scroller.getBoundingClientRect().top + scroller.scrollTop;
      setScrollMargin((prev) => (Math.abs(prev - offset) > 0.5 ? Math.max(0, offset) : prev));
    };
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    if (el.parentElement) observer.observe(el.parentElement);
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [getScrollElement]);

  // A new key function invalidates every measurement in TanStack Virtual. It
  // should change when rows are repacked, never just because the user scrolled.
  const getRowKey = useCallback((index: number) => rows[index]?.key ?? index, [rows]);
  const rowVirtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement,
    scrollMargin,
    estimateSize: (index) => {
      const row = rows[index];
      if (!row) return targetRowHeight + ROW_GAP;
      return row.type === 'header' ? HEADER_ROW_HEIGHT : row.height + ROW_GAP;
    },
    overscan: ROW_OVERSCAN,
    initialRect: { width: 960, height: 800 },
    getItemKey: getRowKey,
  });

  // The photo at the top of the screen, and how far into its row the view is scrolled. When the
  // list reloads (an upload, a finished scan, photos trashed above) or the width changes, the
  // view is put back on that photo instead of keeping a pixel position that now shows
  // something else.
  const scrollAnchorRef = useRef<GridBookmark['anchor']>(null);
  const scrollResetKeyRef = useRef(scrollResetKey);
  const restoring = useRef(true);
  const virtualItems = rowVirtualizer.getVirtualItems();

  // The virtualizer has calculated the new rows by the time this effect runs.
  // scrollMargin changes when the memories strip arrives, including after navigation.
  useLayoutEffect(() => {
    const scroller = getScrollElement();
    if (!scroller || !rows.length) return;
    const reset = scrollResetKeyRef.current !== scrollResetKey;
    scrollResetKeyRef.current = scrollResetKey;
    const initial = restoring.current;
    restoring.current = false;
    const anchor = initial ? bookmark?.anchor : scrollAnchorRef.current;
    let target = reset ? 0 : initial ? bookmark?.top : undefined;
    if (!reset && anchor && (initial || scroller.scrollTop > 0)) {
      const index = allAssetIds.indexOf(anchor.assetId);
      const rowIndex =
        index < 0
          ? -1
          : rows.findIndex((row) => row.type === 'row' && row.start <= index && index < row.end);
      const start = rowIndex >= 0 ? rowVirtualizer.measurementsCache[rowIndex]?.start : undefined;
      if (start !== undefined) target = Math.max(0, start + anchor.delta);
    }
    if (target !== undefined && Math.abs(scroller.scrollTop - target) > 0.5) {
      scroller.scrollTop = target;
    }
    if (reset) scrollAnchorRef.current = null;
  }, [rowVirtualizer, rows, allAssetIds, getScrollElement, scrollResetKey, scrollMargin, bookmark]);

  const [scrollDate, setScrollDate] = useState<{
    label: string;
    top: number;
    right: number;
  } | null>(null);
  const offset = rowVirtualizer.scrollOffset ?? 0;
  const firstVisibleItem = virtualItems.find((item) => item.end > offset + 8);
  const firstVisibleIndex = firstVisibleItem?.index;
  // Save the first visible photo even when the top edge is on its date header.
  // Skip the brief render between programmatic scrolling and its scroll event.
  useEffect(() => {
    const scroller = getScrollElement();
    if (restoring.current || !scroller || Math.abs(scroller.scrollTop - offset) > 1) return;
    const item =
      offset >= scrollMargin
        ? virtualItems.find((v) => v.end > offset + 8 && rows[v.index]?.type === 'row')
        : undefined;
    const row = item ? rows[item.index] : undefined;
    const anchor =
      item && row?.type === 'row'
        ? { assetId: allAssetIds[row.start], delta: offset - item.start }
        : null;
    scrollAnchorRef.current = anchor;
    if (bookmark) {
      bookmark.top = offset;
      bookmark.anchor = anchor;
    }
  });
  useEffect(() => {
    if (!showScrollDate) return;
    const scroller = getScrollElement();
    if (!scroller) return;
    let hideTimer: number | null = null;
    const onScroll = () => {
      const rect = scroller.getBoundingClientRect();
      const top = rect.top + 12;
      const right = Math.max(12, window.innerWidth - rect.right + 18);
      setScrollDate((prev) =>
        prev && prev.top === top && prev.right === right
          ? prev
          : { label: prev?.label ?? '', top, right },
      );
      if (hideTimer !== null) window.clearTimeout(hideTimer);
      hideTimer = window.setTimeout(() => setScrollDate(null), SCROLL_DATE_LINGER_MS);
    };
    scroller.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      scroller.removeEventListener('scroll', onScroll);
      if (hideTimer !== null) window.clearTimeout(hideTimer);
    };
  }, [getScrollElement, showScrollDate]);
  const firstRow = firstVisibleIndex !== undefined ? rows[firstVisibleIndex] : undefined;
  const dateHeader = firstRow?.type === 'row' ? firstRow.header : firstRow;
  const scrollDateLabel =
    showScrollDate && scrollDate && dateHeader ? monthLabel(dateHeader.year, dateHeader.month) : '';

  // While flinging or dragging the scrollbar, tiles that only fly past would each start (and then
  // abort) a thumbnail request. Defer requests until scrolling slows so the tiles you land on
  // load first; tiles that already started loading keep their image.
  const [flinging, setFlinging] = useState(false);
  const requestedThumbIdsRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    const scroller = getScrollElement();
    if (!scroller) return;
    let lastTop = scroller.scrollTop;
    let lastTime = performance.now();
    let settleTimer: number | null = null;
    const onScroll = () => {
      const now = performance.now();
      const speed = Math.abs(scroller.scrollTop - lastTop) / Math.max(1, now - lastTime);
      lastTop = scroller.scrollTop;
      lastTime = now;
      if (speed < FLING_SPEED_PX_PER_MS && settleTimer === null) return;
      if (speed >= FLING_SPEED_PX_PER_MS) setFlinging(true);
      if (settleTimer !== null) window.clearTimeout(settleTimer);
      settleTimer = window.setTimeout(() => {
        settleTimer = null;
        setFlinging(false);
      }, FLING_SETTLE_MS);
    };
    scroller.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      scroller.removeEventListener('scroll', onScroll);
      if (settleTimer !== null) window.clearTimeout(settleTimer);
    };
  }, [getScrollElement]);

  // Trigger cursor pagination when approaching the bottom 25% of loaded rows.
  useEffect(() => {
    if (!hasMore || loadingMore || !onLoadMore || rows.length === 0) return;
    const lastVirtual = virtualItems[virtualItems.length - 1];
    if (!lastVirtual) return;
    const thresholdIndex = Math.floor(rows.length * 0.75);
    if (lastVirtual.index >= thresholdIndex) {
      onLoadMore();
    }
  }, [hasMore, loadingMore, onLoadMore, rows.length, virtualItems]);

  const clearSelection = useCallback(() => {
    setSelectedIds(new Set());
    lastSelectedIdRef.current = null;
    setAlbumPickerOpen(false);
  }, []);

  const hasSelection = selectedIds.size > 0;
  const albumPickerOpenRef = useRef(albumPickerOpen);
  albumPickerOpenRef.current = albumPickerOpen;
  const clearSelectionRef = useRef(clearSelection);
  clearSelectionRef.current = clearSelection;
  const touchLongPressTimerRef = useRef<number | null>(null);
  const touchLongPressStartRef = useRef<{ x: number; y: number } | null>(null);
  const heldTile = useRef<{ id: string; releasedAt: number | null } | null>(null);

  const clearTileLongPress = useCallback(() => {
    if (touchLongPressTimerRef.current !== null) {
      window.clearTimeout(touchLongPressTimerRef.current);
      touchLongPressTimerRef.current = null;
    }
    touchLongPressStartRef.current = null;
  }, []);

  useEffect(() => {
    // A second finger can start outside the tile. It must cancel the
    // pending selection even if neither finger moves before release.
    const cancelMultiTouch = (event: TouchEvent) => {
      if (event.touches.length > 1) clearTileLongPress();
    };
    document.addEventListener('touchstart', cancelMultiTouch, { capture: true, passive: true });
    return () => {
      document.removeEventListener('touchstart', cancelMultiTouch, true);
      clearTileLongPress();
    };
  }, [clearTileLongPress]);

  // Pressing Escape clears active multi-selection cleanly when no modal/lightbox/menu is on top.
  // Keyed strictly on `hasSelection` boolean so selecting more items or toggling albumPicker never
  // re-pushes this layer above open modals/drawers.
  useEffect(() => {
    if (!hasSelection) return;
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || !isTopEscapeLayer(layer)) return;
      if (useAppStore.getState().lightboxAssetId) return;
      event.preventDefault();
      event.stopPropagation();
      if (albumPickerOpenRef.current) {
        setAlbumPickerOpen(false);
        return;
      }
      clearSelectionRef.current();
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [hasSelection]);

  const toggleSelect = useCallback(
    (assetId: string, shiftKey: boolean) => {
      const anchorId = lastSelectedIdRef.current;
      const wantsRange = shiftKey && anchorId !== null;
      const idx = wantsRange ? allAssetIds.indexOf(assetId) : -1;
      const anchor = wantsRange ? allAssetIds.indexOf(anchorId) : -1;
      setSelectedIds((prev) => {
        const next = new Set(prev);
        if (shiftKey && anchor >= 0 && idx >= 0) {
          const start = Math.min(anchor, idx);
          const end = Math.max(anchor, idx);
          for (let i = start; i <= end; i += 1) {
            const target = allAssetIds[i];
            if (target) next.add(target);
          }
        } else {
          if (next.has(assetId)) next.delete(assetId);
          else next.add(assetId);
        }
        return next;
      });
      lastSelectedIdRef.current = assetId;
    },
    [allAssetIds],
  );

  const handleToggleFavorite = (asset: AssetSummary) => {
    if (canMutate) void togglePhotoFavorite(asset.id, asset.is_favorite);
  };

  const handleBulkFavorite = async () => {
    if (!canMutate || selectedIds.size === 0 || bulkBusy) return;
    setBulkBusy(true);
    const ids = Array.from(selectedIds);
    const favorite = !favoritesOnly;
    const generation = profileGeneration();
    const action = favorite ? 'Favorited' : 'Removed from Favorites';
    try {
      const progress = (done: number) => setFavoriteProgress({ done, total: ids.length });
      progress(0);
      const { confirmed, failure } = await saveFavoriteSelection(ids, favorite, progress);
      if (generation !== profileGeneration()) return;
      if (confirmed.length) {
        setSelectedIds((prev) => {
          const next = new Set(prev);
          for (const id of confirmed) next.delete(id);
          return next;
        });
        lastSelectedIdRef.current = null;
        setAlbumPickerOpen(false);
      }
      if (failure || confirmed.length !== ids.length) {
        notifyError(
          new Error(failure ?? 'Some photos are no longer available.'),
          `${action} · ${confirmed.length} of ${ids.length} items`,
        );
      } else {
        notifySuccess(
          favorite
            ? `Favorited ${plural(ids.length, 'item')}`
            : `Removed ${plural(ids.length, 'item')} from Favorites`,
        );
      }
    } catch (err) {
      if (generation === profileGeneration()) notifyError(err, 'Could not update favorites');
    } finally {
      setFavoriteProgress(null);
      setBulkBusy(false);
    }
  };

  // Take trashed photos out of this grid in place: reloading the whole library is slow. Search
  // results, grids that cannot take them out, and stacks that keep other versions reload.
  const takeOutTrashed = (ids: string[]) => {
    const trashed = new Set(ids);
    const keepsOtherVersions =
      !stacksCollapsed &&
      (Array.isArray(assets)
        ? assets.some((a) => trashed.has(a.id) && (a.stack_count ?? 1) > 1)
        : assets.ids.some(
            (id, i) =>
              trashed.has(id) && assets.layout.stack_counts[assets.positions?.[i] ?? i] > 1,
          ));
    onAssetsTrashed?.(ids);
    noteAssetsTrashed(ids);
    if (!onAssetsTrashed || keepsOtherVersions || useAppStore.getState().searchActive) {
      bumpLibraryRevision();
    }
  };

  const handleBulkTrash = async () => {
    if (!canMutate || selectedIds.size === 0) return;
    setBulkBusy(true);
    const ids = Array.from(selectedIds);
    try {
      const res = await trashAssets(ids, stacksCollapsed);
      const changed = trashedTiles(res, ids);
      if (changed.length) takeOutTrashed(changed);
      if (res.incomplete) bumpLibraryRevision();
      notifyTrashed(
        res,
        `Moved ${res.trashed_count} item${res.trashed_count === 1 ? '' : 's'} to Trash`,
      );
      if (changed.length === ids.length) clearSelection();
      else {
        const remaining = new Set(ids);
        for (const id of changed) remaining.delete(id);
        setSelectedIds(remaining);
      }
    } catch (err) {
      notifyError(err, 'Failed to move items to Trash');
    } finally {
      setBulkBusy(false);
    }
  };

  const albumPickerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!albumPickerOpen) return;
    const onPointerDown = (event: Event) => {
      const target = event.target as Node | null;
      if (albumPickerRef.current && target && !albumPickerRef.current.contains(target)) {
        setAlbumPickerOpen(false);
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    return () => document.removeEventListener('pointerdown', onPointerDown);
  }, [albumPickerOpen]);

  const handleOpenAlbumPicker = async () => {
    if (!canMutate) return;
    if (albumPickerOpen) {
      setAlbumPickerOpen(false);
      return;
    }
    setAlbumPickerOpen(true);
    setLoadingAlbums(true);
    try {
      const res = await listAlbums();
      setAlbums(res.items);
    } catch (err) {
      notifyError(err, 'Could not load albums');
    } finally {
      setLoadingAlbums(false);
    }
  };

  const handleAddSelectedToAlbum = async (album: AlbumSummary) => {
    if (!canMutate || selectedIds.size === 0) return;
    setBulkBusy(true);
    const ids = Array.from(selectedIds);
    try {
      const res = await addAlbumAssets(album.id, ids);
      notifySuccess(
        `Added ${res.added_count} item${res.added_count === 1 ? '' : 's'} to "${album.title}"`,
      );
      clearSelection();
    } catch (err) {
      notifyError(err, 'Could not add items to album');
    } finally {
      setBulkBusy(false);
    }
  };

  const handleBulkStack = async () => {
    if (!canMutate || selectedIds.size < 2) return;
    setBulkBusy(true);
    const ids = Array.from(selectedIds);
    try {
      await createStack(ids);
      notifySuccess(`Stacked ${ids.length} photos together`);
      clearSelection();
      bumpLibraryRevision();
    } catch (err) {
      notifyError(err, 'Could not stack selected photos');
    } finally {
      setBulkBusy(false);
    }
  };

  // Tile handlers read the latest state through a ref, so tiles keep the same handlers and
  // only re-render when their own photo, size or selection changes (not on every scroll).
  const isTouchPointer = () =>
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(pointer: coarse)').matches;
  const tileHandlersRef = useRef<TileHandlers | null>(null);
  tileHandlersRef.current = {
    thumbSrc: (asset, isFlinging) => {
      const requested = requestedThumbIdsRef.current;
      if (isFlinging && !requested.has(asset.id)) return undefined;
      requested.add(asset.id);
      return mediaThumbUrl(asset.id, asset.thumb_v);
    },
    touchStart: (e, asset) => {
      if (!(canMutate || Boolean(extraBulkActions)) || e.touches.length !== 1) return;
      clearTileLongPress();
      // Some devices skip the click after a long press. Never consume a new tap.
      heldTile.current = null;
      const touch = e.touches[0];
      touchLongPressStartRef.current = { x: touch.clientX, y: touch.clientY };
      touchLongPressTimerRef.current = window.setTimeout(() => {
        touchLongPressTimerRef.current = null;
        heldTile.current = { id: asset.id, releasedAt: null };
        toggleSelect(asset.id, false);
      }, 420);
    },
    touchMove: (e) => {
      const start = touchLongPressStartRef.current;
      if (!start || e.touches.length !== 1) {
        clearTileLongPress();
        return;
      }
      const touch = e.touches[0];
      if (Math.hypot(touch.clientX - start.x, touch.clientY - start.y) > 10) {
        clearTileLongPress();
      }
    },
    touchEnd: () => {
      clearTileLongPress();
      // The synthesized click comes after the last finger lifts, which
      // can be several seconds after the selection timer fired.
      if (heldTile.current) heldTile.current.releasedAt = performance.now();
    },
    click: (e, asset) => {
      const held = heldTile.current;
      heldTile.current = null;
      if (
        held?.id === asset.id &&
        e.detail > 0 &&
        (held.releasedAt === null || performance.now() - held.releasedAt < 700)
      )
        return;
      if (
        (canMutate || Boolean(extraBulkActions)) &&
        (e.metaKey || e.ctrlKey || e.shiftKey || selectedIds.size > 0)
      ) {
        e.preventDefault();
        toggleSelect(asset.id, e.shiftKey);
        return;
      }
      e.currentTarget.focus({ preventScroll: true });
      selectAsset(asset.id);
      openViewer(asset);
    },
    contextMenu: (e, asset, isSelected) => {
      // On coarse-pointer touch browsers (Android Chrome / mobile Safari), prevent the
      // desktop context menu from colliding with our long-press multi-select gesture.
      if (isTouchPointer()) {
        e.preventDefault();
        return;
      }
      openContextMenu(e, [
        {
          id: 'tile-open',
          label: 'Open in Viewer',
          icon: <Eye size={14} />,
          onSelect: () => {
            selectAsset(asset.id);
            openViewer(asset);
          },
        },
        {
          id: 'tile-inspect',
          label: 'Inspect Details',
          icon: <Info size={14} />,
          onSelect: () => {
            selectAsset(asset.id);
            setInspectorOpen(true);
          },
        },
        ...(canMutate
          ? [
              {
                id: 'tile-fav',
                label: asset.is_favorite ? 'Remove from Favorites' : 'Add to Favorites',
                icon: <Star size={14} />,
                onSelect: () => handleToggleFavorite(asset),
              },
              {
                id: 'tile-select',
                label: isSelected ? 'Deselect Item' : 'Select Item',
                icon: <Check size={14} />,
                onSelect: () => toggleSelect(asset.id, false),
              },
            ]
          : []),
        {
          id: 'tile-download',
          label: 'Download Original',
          icon: <Download size={14} />,
          onSelect: () => {
            triggerAssetDownload(asset.id);
          },
        },
        ...(canMutate
          ? [
              { type: 'separator' as const, id: 'tile-sep-trash' },
              {
                id: 'tile-trash',
                label: 'Move to Trash',
                icon: <Trash2 size={14} />,
                danger: true,
                onSelect: async () => {
                  try {
                    const res = await trashAssets([asset.id], stacksCollapsed);
                    const changed = trashedTiles(res, [asset.id]);
                    if (changed.length) takeOutTrashed(changed);
                    if (res.incomplete) bumpLibraryRevision();
                    notifyTrashed(
                      res,
                      res.trashed_count === 1
                        ? 'Moved item to Trash'
                        : `Moved ${res.trashed_count} items to Trash`,
                    );
                  } catch (err) {
                    notifyError(err, 'Could not move item to Trash');
                  }
                },
              },
            ]
          : []),
      ]);
    },
    toggleSelect: (e, asset) => {
      e.stopPropagation();
      toggleSelect(asset.id, e.shiftKey);
    },
    toggleFavorite: (e, asset) => {
      e.stopPropagation();
      void handleToggleFavorite(asset);
    },
  };
  const tileHandlers = useMemo<TileHandlers>(
    () => ({
      thumbSrc: (asset, isFlinging) => tileHandlersRef.current!.thumbSrc(asset, isFlinging),
      touchStart: (e, asset) => tileHandlersRef.current!.touchStart(e, asset),
      touchMove: (e) => tileHandlersRef.current!.touchMove(e),
      touchEnd: () => tileHandlersRef.current!.touchEnd(),
      click: (e, asset) => tileHandlersRef.current!.click(e, asset),
      contextMenu: (e, asset, isSelected) =>
        tileHandlersRef.current!.contextMenu(e, asset, isSelected),
      toggleSelect: (e, asset) => tileHandlersRef.current!.toggleSelect(e, asset),
      toggleFavorite: (e, asset) => tileHandlersRef.current!.toggleFavorite(e, asset),
    }),
    [],
  );
  const selectable = canMutate || Boolean(extraBulkActions);

  const renderRow = (row: JustifiedRow) => {
    if (row.type === 'header') {
      return (
        <div className="timeline-date-header">
          <span>{row.label}</span>
          <span>{row.count}</span>
        </div>
      );
    }

    return (
      <div className="timeline-row" style={{ height: row.height }}>
        {layoutRowTiles(row, assets).map((item) => {
          const id = allAssetIds[item.index];
          return (
            <TimelineTile
              key={id}
              source={Array.isArray(assets) ? assets[item.index] : assets}
              index={item.index}
              width={item.width}
              height={item.height}
              isSelected={selectedIds.has(id)}
              flinging={flinging}
              selectable={selectable}
              canMutate={canMutate}
              handlers={tileHandlers}
            />
          );
        })}
      </div>
    );
  };

  // Fallback for jsdom environments where scroll container clientHeight === 0
  const useFallbackRows = virtualItems.length === 0 && rows.length > 0;

  // Forget tiles that scrolled away, so the list of started thumbnails does not grow with every
  // photo ever shown. Only while not flinging: tiles on screen then all have their image.
  useEffect(() => {
    const requested = requestedThumbIdsRef.current;
    if (flinging || requested.size <= REQUESTED_THUMBS_CAP) return;
    const shownRows = useFallbackRows
      ? rows.slice(0, 40)
      : virtualItems.map((item) => rows[item.index]);
    const shown = new Set<string>();
    for (const row of shownRows) {
      if (row?.type !== 'row') continue;
      for (let i = row.start; i < row.end; i++) {
        const id = allAssetIds[i];
        if (id !== undefined && requested.has(id)) shown.add(id);
      }
    }
    requestedThumbIdsRef.current = shown;
  });

  return (
    <div
      ref={containerRef}
      className={`justified-timeline${selectedIds.size > 0 ? ' has-selection' : ''}`}
    >
      {showScrollDate && scrollDate && scrollDateLabel && (
        <div
          className="timeline-scroll-date"
          style={{ top: scrollDate.top, right: scrollDate.right }}
          aria-hidden="true"
        >
          {scrollDateLabel}
        </div>
      )}
      {useFallbackRows ? (
        <div className="stack" style={{ gap: ROW_GAP }}>
          {rows.slice(0, 40).map((row) => (
            <div key={row.key}>{renderRow(row)}</div>
          ))}
        </div>
      ) : (
        <div
          style={{
            position: 'relative',
            width: '100%',
            height: rowVirtualizer.getTotalSize(),
          }}
        >
          {virtualItems.map((virtualRow) => {
            const row = rows[virtualRow.index];
            if (!row) return null;
            return (
              <div
                key={row.key}
                data-index={virtualRow.index}
                style={{
                  position: 'absolute',
                  top: 0,
                  left: 0,
                  width: '100%',
                  height: `${virtualRow.size}px`,
                  boxSizing: 'border-box',
                  overflow: 'hidden',
                  transform: `translateY(${virtualRow.start - scrollMargin}px)`,
                }}
              >
                {renderRow(row)}
              </div>
            );
          })}
        </div>
      )}

      {loadingMore && (
        <div className="view-loading" style={{ padding: '16px 0' }} role="status">
          Loading more…
        </div>
      )}

      {!loadingMore && loadMoreError && onLoadMore && (
        <div
          className="row"
          style={{ justifyContent: 'center', gap: 10, padding: '14px 0' }}
          role="alert"
        >
          <span className="view-subtitle" style={{ marginTop: 0 }}>
            Couldn&apos;t load more items.
          </span>
          <button type="button" className="button" onClick={onLoadMore}>
            Retry
          </button>
        </div>
      )}

      {selectedIds.size > 0 && (
        <div
          className="bulk-action-bar"
          role="region"
          aria-label="Bulk selection actions"
          style={{ position: 'fixed' }}
        >
          <span aria-live="polite" style={{ fontSize: 12, fontWeight: 500, padding: '0 6px' }}>
            {favoriteProgress === null
              ? `${selectedIds.size} selected`
              : `Updating favorites · ${favoriteProgress.done} of ${favoriteProgress.total}`}
          </span>

          {canMutate && (
            <>
              <button
                type="button"
                className="button"
                disabled={bulkBusy}
                onClick={() => void handleBulkFavorite()}
              >
                {favoritesOnly ? <StarOff size={13} /> : <Star size={13} />}
                {favoritesOnly ? 'Remove from Favorites' : 'Favorite'}
              </button>

              {selectedIds.size >= 2 && (
                <button
                  type="button"
                  className="button"
                  disabled={bulkBusy}
                  onClick={() => void handleBulkStack()}
                >
                  <Layers size={13} />
                  Stack
                </button>
              )}

              <div ref={albumPickerRef}>
                <button
                  type="button"
                  className="button"
                  disabled={bulkBusy}
                  aria-expanded={albumPickerOpen}
                  aria-haspopup="dialog"
                  onClick={() => void handleOpenAlbumPicker()}
                >
                  <FolderPlus size={13} />
                  Add to Album
                </button>

                {albumPickerOpen && (
                  <div
                    className="panel stack"
                    role="dialog"
                    aria-label="Choose album"
                    style={{
                      position: 'absolute',
                      bottom: 'calc(100% + 8px)',
                      left: '50%',
                      transform: 'translateX(-50%)',
                      width: 'min(260px, calc(100vw - 32px))',
                      maxHeight: 240,
                      overflowY: 'auto',
                      padding: 8,
                      zIndex: 1000,
                      boxShadow: '0 10px 28px #000b',
                    }}
                  >
                    <div className="row" style={{ justifyContent: 'space-between' }}>
                      <strong style={{ fontSize: 12 }}>Select Album</strong>
                      <button
                        type="button"
                        className="icon-button"
                        aria-label="Close album picker"
                        onClick={() => setAlbumPickerOpen(false)}
                      >
                        <X size={13} />
                      </button>
                    </div>
                    {loadingAlbums ? (
                      <div className="view-subtitle">Loading albums…</div>
                    ) : albums.length === 0 ? (
                      <div className="view-subtitle">No albums created yet.</div>
                    ) : (
                      albums.map((album) => (
                        <button
                          key={album.id}
                          type="button"
                          className="button button-quiet"
                          style={{ justifyContent: 'space-between', width: '100%' }}
                          onClick={() => void handleAddSelectedToAlbum(album)}
                        >
                          <span
                            style={{
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                            }}
                          >
                            {album.title}
                          </span>
                          <span className="view-subtitle" style={{ marginTop: 0 }}>
                            {album.asset_count}
                          </span>
                        </button>
                      ))
                    )}
                  </div>
                )}
              </div>
            </>
          )}

          {extraBulkActions?.(Array.from(selectedIds), clearSelection)}

          {canExportToFolder() && (
            <button
              type="button"
              className="button"
              disabled={bulkBusy}
              title="Copy the original files to a folder"
              onClick={() =>
                void exportPhotosToFolder(
                  Array.from(selectedIds),
                  plural(selectedIds.size, 'photo'),
                )
              }
            >
              <FolderOutput size={14} />
              <span>Export</span>
            </button>
          )}

          {canMutate && (
            <button
              type="button"
              className="button button-danger-quiet"
              disabled={bulkBusy}
              onClick={() => void handleBulkTrash()}
            >
              <Trash2 size={13} />
              Move to Trash
            </button>
          )}

          <button type="button" className="button button-quiet" onClick={clearSelection}>
            Clear
          </button>
        </div>
      )}
    </div>
  );
};
