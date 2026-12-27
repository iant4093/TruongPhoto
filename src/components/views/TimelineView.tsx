import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Folder,
  FolderOpen,
  FolderPlus,
  Images,
  Layers,
  Upload,
  X,
  Heart,
} from 'lucide-react';
import {
  applyTimelinePlaceholders,
  getTimelineLayout,
  getTimelinePlaceholders,
  layoutMatchesAssets,
  listFolderSubfolders,
  timelineLayoutToAssets,
} from '../../lib/api';
import { onProfileReset, profileGeneration } from '../../lib/profileCache';
import {
  cachedLayoutHolds,
  noteCachedLayout,
  readCachedLayout,
  writeCachedLayout,
} from '../../lib/layoutCache';
import { patchFavoritesList, type DroppedFavorite } from '../../lib/assetPatches';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { plural } from '../../lib/format';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary, FolderSubfolderView } from '../../types/api';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { OnThisDay } from '../OnThisDay';
import { EmptyState, ViewHeader } from '../ui';

// Allow the browser to reclaim a large timeline when another view (especially
// Ask AI) needs the memory. The layout on disk is still available on return.
type TimelineSnapshot = {
  key: string;
  /** Library revision it was current for: anything changed since means it isn't shown. */
  revision: number;
  items: AssetSummary[];
  total: number;
};
let lastTimeline: WeakRef<TimelineSnapshot> | null = null;

let lastScope: {
  user: string;
  folder: string | null;
  path: string | null;
  collapsed: boolean;
  favorites: boolean;
  top: number;
} | null = null;
onProfileReset(() => {
  lastScope = null;
  lastTimeline = null;
});

const timelineCacheKey = (userId: string | null, params: object) =>
  `${userId ?? 'anon'}|${JSON.stringify(params)}`;

export const TimelineView: React.FC = () => {
  const folders = useAppStore((s) => s.folders);
  const user = useAppStore((s) => s.user);
  const allowed = useAppStore((s) => s.allowedFolderIds);
  const userId = useMemo(
    () => JSON.stringify([user?.id, user?.role, allowed]),
    [user?.id, user?.role, allowed],
  );
  const prior = lastScope?.user === userId ? lastScope : null;
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  const setUploadModalOpen = useAppStore((s) => s.setUploadModalOpen);
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  // Same rule as the header's Upload button: contributors need the uploads folder.
  const canUpload =
    user?.role === 'admin' ||
    (user?.role === 'contributor' && folders.some((f) => f.is_managed_uploads));

  // Folder / nested subfolder / stack-collapse filter state
  const [selectedFolderId, setSelectedFolderId] = useState<string | null>(prior?.folder ?? null);
  const [selectedPathPrefix, setSelectedPathPrefix] = useState<string | null>(prior?.path ?? null);
  const [collapseStacks, setCollapseStacks] = useState<boolean>(prior?.collapsed ?? true);
  // Heart filter: show only favourites (replaces the separate Favorites page in the sidebar).
  const [favoritesOnly, setFavoritesOnly] = useState(prior?.favorites ?? false);
  const [folderPickerOpen, setFolderPickerOpen] = useState(false);
  const [subfoldersByFolder, setSubfoldersByFolder] = useState<
    Record<string, FolderSubfolderView[]>
  >({});
  const [expandedFolders, setExpandedFolders] = useState<Record<string, boolean>>({});
  const [expandedSubpaths, setExpandedSubpaths] = useState<Record<string, boolean>>({});
  const [loadingSubfoldersFor, setLoadingSubfoldersFor] = useState<string | null>(null);

  const params = useMemo(
    () => ({
      folder_id: selectedFolderId ?? undefined,
      path_prefix: selectedFolderId && selectedPathPrefix ? selectedPathPrefix : undefined,
      collapse_stacks: collapseStacks,
      favorite: favoritesOnly ? true : undefined,
    }),
    [selectedFolderId, selectedPathPrefix, collapseStacks, favoritesOnly],
  );
  const viewKey = useMemo(() => timelineCacheKey(userId, params), [userId, params]);
  const snapshot = lastTimeline?.deref();
  const remembered =
    snapshot?.key === viewKey && snapshot.revision === libraryRevision ? snapshot : null;
  const rendered = useRef(remembered ? { key: viewKey, revision: libraryRevision } : null);
  const [items, setItems] = useState<AssetSummary[]>(() => remembered?.items ?? []);
  const [totalCount, setTotalCount] = useState(() => remembered?.total ?? 0);
  const [loading, setLoading] = useState(() => !remembered);
  // Which filter the tiles on screen belong to; changes only once that filter's photos show.
  const [shownKey, setShownKey] = useState<string | null>(() => remembered?.key ?? null);
  const [error, setError] = useState<string | null>(null);

  const hasLoadedOnceRef = useRef(Boolean(remembered));
  // The tiles on screen, kept current as soon as they are set (not only after the next render).
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const showItems = useCallback((next: AssetSummary[]) => {
    itemsRef.current = next;
    setItems(next);
  }, []);
  const pickerRef = useRef<HTMLDivElement | null>(null);

  const selectedFolder = useMemo(
    () => (selectedFolderId ? (folders.find((f) => f.id === selectedFolderId) ?? null) : null),
    [folders, selectedFolderId],
  );

  // If a previously selected folder was deleted in Settings, reset cleanly to All Folders.
  useEffect(() => {
    if (selectedFolderId && folders.length > 0 && !folders.some((f) => f.id === selectedFolderId)) {
      setSelectedFolderId(null);
      setSelectedPathPrefix(null);
    }
  }, [folders, selectedFolderId]);

  // Clear cached subfolder trees whenever library content changes so new directories appear.
  useEffect(() => {
    setSubfoldersByFolder({});
  }, [libraryRevision]);

  // Close folder picker on outside click or Escape.
  useEffect(() => {
    if (!folderPickerOpen) return;
    const layer = pushEscapeLayer();
    const onMouseDown = (event: MouseEvent) => {
      if (pickerRef.current && !pickerRef.current.contains(event.target as Node)) {
        setFolderPickerOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        setFolderPickerOpen(false);
      }
    };
    document.addEventListener('mousedown', onMouseDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onMouseDown);
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [folderPickerOpen]);

  const ensureSubfoldersLoaded = useCallback(
    async (folderId: string) => {
      if (subfoldersByFolder[folderId] !== undefined) return;
      setLoadingSubfoldersFor(folderId);
      try {
        const res = await listFolderSubfolders(folderId);
        setSubfoldersByFolder((prev) => ({ ...prev, [folderId]: res.items }));
      } catch {
        setSubfoldersByFolder((prev) => ({ ...prev, [folderId]: [] }));
      } finally {
        setLoadingSubfoldersFor((cur) => (cur === folderId ? null : cur));
      }
    },
    [subfoldersByFolder],
  );

  const toggleExpandFolder = (folderId: string) => {
    const next = !expandedFolders[folderId];
    setExpandedFolders((prev) => ({ ...prev, [folderId]: next }));
    if (next) {
      void ensureSubfoldersLoaded(folderId);
    }
  };

  const selectAllFolders = () => {
    setSelectedFolderId(null);
    setSelectedPathPrefix(null);
    setFolderPickerOpen(false);
  };

  const selectFolder = (folderId: string, pathPrefix: string | null = null) => {
    setSelectedFolderId(folderId);
    setSelectedPathPrefix(pathPrefix);
    setFolderPickerOpen(false);
  };

  // Load the whole timeline's layout index at once so the scrollbar spans the full library and
  // can be dragged from top to bottom; thumbnails still load only for tiles on screen.
  const layoutRequest = useRef<AbortController | null>(null);
  const loadInitial = useCallback(async () => {
    layoutRequest.current?.abort();
    const controller = new AbortController();
    layoutRequest.current = controller;
    if (!hasLoadedOnceRef.current) {
      setLoading(true);
    }
    setError(null);
    const cacheKey = viewKey;
    const generation = profileGeneration();
    const isCurrent = () => !controller.signal.aborted && generation === profileGeneration();
    if (rendered.current && rendered.current.key !== cacheKey) {
      setLoading(true);
      hasLoadedOnceRef.current = false;
      rendered.current = null;
    }
    // Draw the last known layout straight away on first open, then refresh it from the server.
    if (!hasLoadedOnceRef.current) {
      void readCachedLayout(cacheKey).then((cached) => {
        if (!cached || !isCurrent() || hasLoadedOnceRef.current) return;
        const assets = timelineLayoutToAssets(cached);
        noteCachedLayout(cacheKey, assets);
        showItems(assets);
        setShownKey(cacheKey);
        setTotalCount(cached.total_count);
        setLoading(false);
      });
    }
    try {
      const layout = await getTimelineLayout(params, controller.signal);
      if (!isCurrent()) return;
      rendered.current = { key: cacheKey, revision: libraryRevision };
      hasLoadedOnceRef.current = true;
      const onScreen = itemsRef.current;
      // Nothing changed (the usual case at startup, drawn from the cache): leave the timeline be.
      const unchanged = layoutMatchesAssets(layout, onScreen);
      // Blurred placeholders already on screen are kept for the same photo and thumbnail.
      const assets = unchanged ? onScreen : timelineLayoutToAssets(layout, onScreen);
      if (!unchanged) showItems(assets);
      setShownKey(cacheKey);
      setTotalCount(layout.total_count);
      // Written once per refresh, with the placeholders when they come. `shown` is given when the
      // tiles are exactly what is written; then nothing is written if the cache holds them.
      const saveLayout = (shown: AssetSummary[] | null, hashes?: (string | null)[]) => {
        if (shown && cachedLayoutHolds(cacheKey, shown)) return;
        const placeholder_hashes = hashes ?? assets.map((a) => a.placeholder_hash ?? null);
        void writeCachedLayout(cacheKey, { ...layout, placeholder_hashes }, shown ?? undefined);
      };
      if (assets.every((a) => a.placeholder_hash)) {
        // Only favourites changed or photos were removed: every placeholder is already here.
        saveLayout(assets);
        return;
      }
      // Blurred placeholders come separately so the timeline can draw first.
      void getTimelinePlaceholders(params, controller.signal)
        .then((ph) => {
          if (!isCurrent()) return;
          if (
            !ph ||
            ph.ids_fingerprint !== layout.ids_fingerprint ||
            !Array.isArray(ph.hashes) ||
            ph.hashes.length !== layout.ids.length
          ) {
            saveLayout(assets);
            return;
          }
          const current = itemsRef.current;
          const shown = applyTimelinePlaceholders(current, layout.ids, ph.hashes);
          if (shown !== current) showItems(shown);
          // Tiles changed on screen meanwhile (a favourite, a trashed photo) are not what is cached.
          saveLayout(current === assets ? shown : null, ph.hashes);
        })
        .catch(() => {
          if (isCurrent()) saveLayout(assets);
        });
    } catch (err) {
      if (!isCurrent()) return;
      setError(errorMessage(err));
    } finally {
      if (isCurrent()) {
        setLoading(false);
      }
    }
  }, [params, viewKey, libraryRevision, showItems]);

  useEffect(() => {
    void loadInitial();
    return () => {
      layoutRequest.current?.abort();
    };
  }, [loadInitial]);

  // Save only the visible profile's filters and one scroll offset. The parent
  // resets its shared viewport when navigation changes, before the next frame.
  const initialTop = useRef(prior?.top ?? 0);
  const listAnchor = useRef<HTMLDivElement>(null);
  const ready = !loading && items.length > 0;
  useEffect(() => {
    lastScope = {
      user: userId,
      folder: selectedFolderId,
      path: selectedPathPrefix,
      collapsed: collapseStacks,
      favorites: favoritesOnly,
      top: initialTop.current,
    };
  }, [userId, selectedFolderId, selectedPathPrefix, collapseStacks, favoritesOnly]);
  useEffect(() => {
    const scroller = listAnchor.current?.closest<HTMLElement>('.content-viewport');
    if (!ready || !scroller) return;
    const scope = lastScope;
    const frame = requestAnimationFrame(() => {
      scroller.scrollTop = initialTop.current;
      initialTop.current = 0;
    });
    const save = () => {
      if (scope) scope.top = scroller.scrollTop;
    };
    scroller.addEventListener('scroll', save, { passive: true });
    return () => {
      cancelAnimationFrame(frame);
      scroller.removeEventListener('scroll', save);
    };
  }, [viewKey, ready]);
  useEffect(() => {
    if (
      loading ||
      error ||
      rendered.current?.key !== viewKey ||
      rendered.current.revision !== libraryRevision
    )
      return;
    lastTimeline =
      typeof WeakRef === 'undefined'
        ? null
        : new WeakRef({
            key: viewKey,
            revision: libraryRevision,
            items,
            total: totalCount,
          });
  }, [error, items, libraryRevision, loading, totalCount, viewKey]);

  // With the heart filter on, unfavourited photos leave the list and favouriting one again
  // puts it back.
  const droppedRef = useRef(new Map<string, DroppedFavorite>());
  useEffect(() => {
    droppedRef.current.clear();
  }, [viewKey]);
  const handleAssetUpdated = useCallback(
    (assetId: string, patch: Partial<AssetSummary>) => {
      if (!favoritesOnly) {
        const prev = itemsRef.current;
        const index = prev.findIndex((a) => a.id === assetId);
        if (index < 0) return;
        const next = prev.slice();
        next[index] = { ...prev[index], ...patch };
        showItems(next);
        return;
      }
      const result = patchFavoritesList(itemsRef.current, droppedRef.current, assetId, patch);
      if (result === 'reload') {
        void loadInitial();
        return;
      }
      if (result.items === itemsRef.current) return;
      showItems(result.items);
      if (result.countDelta !== 0) {
        setTotalCount((prev) => Math.max(0, prev + result.countDelta));
      }
    },
    [favoritesOnly, loadInitial, showItems],
  );

  // Several photos changed at once (bulk favourite): one update instead of one per photo.
  const handleAssetsUpdated = useCallback(
    (assetIds: string[], patch: Partial<AssetSummary>) => {
      if (favoritesOnly) {
        for (const id of assetIds) handleAssetUpdated(id, patch);
        return;
      }
      const wanted = new Set(assetIds);
      const prev = itemsRef.current;
      let changed = false;
      const next = prev.map((a) => {
        if (!wanted.has(a.id)) return a;
        changed = true;
        return { ...a, ...patch };
      });
      if (changed) showItems(next);
    },
    [favoritesOnly, handleAssetUpdated, showItems],
  );

  const handleAssetsTrashed = useCallback(
    (assetIds: string[]) => {
      const removed = new Set(assetIds);
      showItems(itemsRef.current.filter((a) => !removed.has(a.id)));
      setTotalCount((prev) => Math.max(0, prev - assetIds.length));
    },
    [showItems],
  );

  const activeScopeLabel = useMemo(() => {
    if (!selectedFolder) return 'All Folders';
    if (!selectedPathPrefix) return selectedFolder.name;
    const leaf = selectedPathPrefix.split('/').pop() ?? selectedPathPrefix;
    return `${selectedFolder.name} / ${leaf}`;
  }, [selectedFolder, selectedPathPrefix]);

  const breadcrumbSegments = useMemo(() => {
    if (!selectedFolder) return [];
    const segs: Array<{ label: string; pathPrefix: string | null }> = [
      { label: selectedFolder.name, pathPrefix: null },
    ];
    if (selectedPathPrefix) {
      let accum = '';
      for (const part of selectedPathPrefix.split('/').filter(Boolean)) {
        accum = accum ? `${accum}/${part}` : part;
        segs.push({ label: part, pathPrefix: accum });
      }
    }
    return segs;
  }, [selectedFolder, selectedPathPrefix]);

  const subtitle = useMemo(() => {
    if (loading && !hasLoadedOnceRef.current) return '\u00A0';
    const base = selectedFolder
      ? selectedPathPrefix
        ? `${plural(totalCount, 'photo')} in ${selectedFolder.name} / ${selectedPathPrefix}`
        : `${plural(totalCount, 'photo')} in ${selectedFolder.name}`
      : `${plural(totalCount, 'photo')} in ${plural(folders.length, 'folder')}`;
    const scoped = favoritesOnly ? base.replace(/photos?/, (w) => `favorite ${w}`) : base;
    return collapseStacks ? scoped : `${scoped} · unstacked`;
  }, [
    collapseStacks,
    favoritesOnly,
    folders.length,
    loading,
    selectedFolder,
    selectedPathPrefix,
    totalCount,
  ]);

  // Helper to render nested subfolder tree rows for a given watched folder
  const renderSubfolderTree = (folderId: string, subs: FolderSubfolderView[]) => {
    if (subs.length === 0) {
      return <div className="folder-picker-empty">No subfolders</div>;
    }
    const childrenByParent = new Map<string | null, FolderSubfolderView[]>();
    for (const sub of subs) {
      const list = childrenByParent.get(sub.parent_path) ?? [];
      list.push(sub);
      childrenByParent.set(sub.parent_path, list);
    }

    const renderLevel = (parentPath: string | null): React.ReactNode => {
      const nodes = childrenByParent.get(parentPath);
      if (!nodes || nodes.length === 0) return null;
      return nodes.map((node) => {
        const subKey = `${folderId}:${node.path}`;
        const hasChildren = (childrenByParent.get(node.path)?.length ?? 0) > 0;
        const isExpanded = Boolean(expandedSubpaths[subKey]);
        const isSelected = selectedFolderId === folderId && selectedPathPrefix === node.path;
        return (
          <React.Fragment key={subKey}>
            <div
              className={`folder-picker-row${isSelected ? ' is-active' : ''}`}
              style={{ paddingLeft: 26 + node.depth * 14 }}
            >
              {hasChildren ? (
                <button
                  type="button"
                  className="folder-picker-chevron"
                  aria-label={isExpanded ? `Collapse ${node.name}` : `Expand ${node.name}`}
                  aria-expanded={isExpanded}
                  onClick={(e) => {
                    e.stopPropagation();
                    setExpandedSubpaths((prev) => ({ ...prev, [subKey]: !prev[subKey] }));
                  }}
                >
                  {isExpanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                </button>
              ) : (
                <span className="folder-picker-chevron-spacer" aria-hidden="true" />
              )}
              <button
                type="button"
                className="folder-picker-item-btn"
                onClick={() => selectFolder(folderId, node.path)}
              >
                <Folder size={13} className="folder-picker-icon" />
                <span className="folder-picker-name">{node.name}</span>
                <span className="folder-picker-count">{node.asset_count}</span>
                {isSelected && <Check size={13} className="folder-picker-check" />}
              </button>
            </div>
            {hasChildren && isExpanded && renderLevel(node.path)}
          </React.Fragment>
        );
      });
    };

    return renderLevel(null);
  };

  return (
    <div>
      <ViewHeader
        title="Photos"
        subtitle={subtitle}
        actions={
          folders.length > 0 ? (
            <>
              <button
                type="button"
                className={`button${favoritesOnly ? ' button-primary' : ''}`}
                aria-pressed={favoritesOnly}
                aria-label="Show only favorites"
                title={favoritesOnly ? 'Showing favorites only' : 'Show only favorites'}
                onClick={() => setFavoritesOnly((v) => !v)}
              >
                <Heart size={14} fill={favoritesOnly ? 'currentColor' : 'none'} />
              </button>
              <div className="folder-picker-wrap" ref={pickerRef}>
                <button
                  type="button"
                  className={`button folder-picker-trigger${selectedFolderId ? ' is-filtered' : ''}`}
                  aria-haspopup="dialog"
                  aria-expanded={folderPickerOpen}
                  aria-label={`Folder filter: ${activeScopeLabel}`}
                  onClick={() => setFolderPickerOpen((open) => !open)}
                >
                  {selectedFolderId ? <FolderOpen size={14} /> : <Folder size={14} />}
                  <span className="folder-picker-trigger-label">{activeScopeLabel}</span>
                  <ChevronDown size={13} />
                </button>

                {folderPickerOpen && (
                  <div
                    className="folder-picker-popover"
                    role="dialog"
                    aria-label="Filter timeline by folder"
                  >
                    <div className="folder-picker-section-label">Library Scope</div>
                    <div
                      className={`folder-picker-row${selectedFolderId === null ? ' is-active' : ''}`}
                    >
                      <span className="folder-picker-chevron-spacer" aria-hidden="true" />
                      <button
                        type="button"
                        className="folder-picker-item-btn"
                        onClick={selectAllFolders}
                      >
                        <Images size={14} className="folder-picker-icon" />
                        <span className="folder-picker-name">All Folders</span>
                        {selectedFolderId === null && (
                          <Check size={13} className="folder-picker-check" />
                        )}
                      </button>
                    </div>

                    <div className="folder-picker-divider" />
                    <div className="folder-picker-section-label">Watched Folders</div>
                    <div className="folder-picker-list">
                      {folders.map((folder) => {
                        const isExpanded = Boolean(expandedFolders[folder.id]);
                        const isFolderSelected =
                          selectedFolderId === folder.id && selectedPathPrefix === null;
                        const subs = subfoldersByFolder[folder.id];
                        const isLoadingSubs = loadingSubfoldersFor === folder.id;
                        return (
                          <React.Fragment key={folder.id}>
                            <div
                              className={`folder-picker-row${isFolderSelected ? ' is-active' : ''}`}
                            >
                              <button
                                type="button"
                                className="folder-picker-chevron"
                                aria-label={
                                  isExpanded
                                    ? `Hide subfolders of ${folder.name}`
                                    : `Browse subfolders of ${folder.name}`
                                }
                                aria-expanded={isExpanded}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  toggleExpandFolder(folder.id);
                                }}
                              >
                                {isExpanded ? (
                                  <ChevronDown size={12} />
                                ) : (
                                  <ChevronRight size={12} />
                                )}
                              </button>
                              <button
                                type="button"
                                className="folder-picker-item-btn"
                                onClick={() => selectFolder(folder.id, null)}
                              >
                                <Folder size={14} className="folder-picker-icon" />
                                <span className="folder-picker-name">{folder.name}</span>
                                <span className="folder-picker-count">{folder.asset_count}</span>
                                {isFolderSelected && (
                                  <Check size={13} className="folder-picker-check" />
                                )}
                              </button>
                            </div>
                            {isExpanded &&
                              (isLoadingSubs ? (
                                <div className="folder-picker-empty">Loading subfolders…</div>
                              ) : subs ? (
                                renderSubfolderTree(folder.id, subs)
                              ) : null)}
                          </React.Fragment>
                        );
                      })}
                    </div>

                    <div className="folder-picker-divider" />
                    <label className="folder-picker-stack-toggle">
                      <span className="row" style={{ gap: 7 }}>
                        <Layers size={13} />
                        <span>Stack edited &amp; RAW versions</span>
                      </span>
                      <input
                        type="checkbox"
                        checked={collapseStacks}
                        onChange={(e) => setCollapseStacks(e.target.checked)}
                      />
                    </label>
                  </div>
                )}
              </div>
            </>
          ) : undefined
        }
      />

      {selectedFolder && (
        <div className="folder-breadcrumbs" aria-label="Active folder filter">
          <button type="button" className="folder-breadcrumb-btn" onClick={selectAllFolders}>
            All Folders
          </button>
          {breadcrumbSegments.map((seg, idx) => {
            const isLast = idx === breadcrumbSegments.length - 1;
            return (
              <React.Fragment key={seg.pathPrefix ?? 'root'}>
                <ChevronRight size={12} className="folder-breadcrumb-sep" aria-hidden="true" />
                <button
                  type="button"
                  className={`folder-breadcrumb-btn${isLast ? ' is-current' : ''}`}
                  disabled={isLast}
                  onClick={() => selectFolder(selectedFolder.id, seg.pathPrefix)}
                >
                  {seg.label}
                </button>
              </React.Fragment>
            );
          })}
          <button
            type="button"
            className="folder-breadcrumb-clear"
            aria-label="Clear folder filter"
            title="Show all folders"
            onClick={selectAllFolders}
          >
            <X size={12} />
          </button>
        </div>
      )}

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void loadInitial()}>
            Retry
          </button>
        </div>
      )}

      {!selectedFolder && !favoritesOnly && !loading && items.length > 0 && <OnThisDay />}

      {loading ? (
        <div className="view-loading" role="status">
          Loading timeline…
        </div>
      ) : items.length > 0 ? (
        <>
          <div ref={listAnchor} style={{ display: 'contents' }} />
          <JustifiedTimeline
            assets={items}
            stacksCollapsed={collapseStacks}
            showScrollDate
            scrollResetKey={shownKey}
            onAssetsUpdated={handleAssetsUpdated}
            onAssetUpdated={handleAssetUpdated}
            onAssetsTrashed={handleAssetsTrashed}
          />
        </>
      ) : favoritesOnly ? (
        <EmptyState
          icon={<Heart size={28} strokeWidth={1.3} />}
          title="No favorites yet"
          description="Tap the heart on a photo to add it to your favorites."
          actions={
            <button type="button" className="button" onClick={() => setFavoritesOnly(false)}>
              Show all photos
            </button>
          }
        />
      ) : selectedFolder ? (
        <EmptyState
          icon={<FolderOpen size={28} strokeWidth={1.3} />}
          title="No photos in this folder"
          description={`No media matched ${activeScopeLabel}.`}
          actions={
            <button type="button" className="button button-primary" onClick={selectAllFolders}>
              Show All Folders
            </button>
          }
        />
      ) : folders.length === 0 ? (
        <EmptyState
          icon={<Images size={28} strokeWidth={1.3} />}
          title="No watched folders yet"
          description="Add a folder in Settings or upload photos."
          actions={
            <>
              {canUpload && (
                <button
                  type="button"
                  className="button button-primary"
                  onClick={() => setUploadModalOpen(true)}
                >
                  <Upload size={14} />
                  Upload Media
                </button>
              )}
              <button
                type="button"
                className="button"
                onClick={() => setActiveNav('settings', 'folders')}
              >
                <FolderPlus size={14} />
                Add a watched folder in Settings
              </button>
            </>
          }
        />
      ) : (
        <EmptyState
          icon={<Images size={28} strokeWidth={1.3} />}
          title="No media indexed yet"
          description="Upload photos or scan a folder in Settings."
          actions={
            canUpload ? (
              <button
                type="button"
                className="button button-primary"
                onClick={() => setUploadModalOpen(true)}
              >
                <Upload size={14} />
                Upload Media
              </button>
            ) : undefined
          }
        />
      )}
    </div>
  );
};
