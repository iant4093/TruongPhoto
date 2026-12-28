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
  Star,
} from 'lucide-react';
import { getTimelineLayout, getTimelinePlaceholders, listFolderSubfolders } from '../../lib/api';
import { onProfileReset, profileGeneration } from '../../lib/profileCache';
import {
  cachedLayoutHolds,
  cachedLayoutTag,
  noteCachedLayout,
  readCachedLayout,
  writeCachedLayout,
} from '../../lib/layoutCache';
import {
  needsTimelinePreviews,
  patchTimeline,
  refreshTimeline,
  timelineIndex,
  withTimelinePreviews,
  type TimelineIndex,
} from '../../lib/timelineIndex';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { plural } from '../../lib/format';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type { AssetSummary, FolderSubfolderView } from '../../types/api';
import { subscribeAssetPatches, subscribeFavoriteBatches } from '../../lib/assetPatches';
import { JustifiedTimeline, type GridBookmark } from '../JustifiedTimeline';
import { OnThisDay } from '../OnThisDay';
import { EmptyState, ViewHeader } from '../ui';

// Allow the browser to reclaim a large timeline when another view (especially
// Ask AI) needs the memory. The layout on disk is still available on return.
type TimelineSnapshot = {
  key: string;
  /** Library revision it was current for: anything changed since means it isn't shown. */
  revision: number;
  items: TimelineIndex;
};
let lastTimeline: WeakRef<TimelineSnapshot> | null = null;

let lastScope: {
  user: string;
  folder: string | null;
  path: string | null;
  collapsed: boolean;
  favorites: boolean;
  bookmark: GridBookmark;
} | null = null;
onProfileReset(() => {
  lastScope = null;
  lastTimeline = null;
});

const timelineCacheKey = (userId: string | null, params: object) =>
  `${userId ?? 'anon'}|${JSON.stringify(params)}`;

// Only mounted while its folder is expanded and the picker is open. Successful
// results stay in the picker cache, closing it cancels outstanding reads.
const SubfolderRequest: React.FC<{
  folderId: string;
  name: string;
  onLoaded: (id: string, items: FolderSubfolderView[]) => void;
}> = ({ folderId, name, onLoaded }) => {
  const [attempt, setAttempt] = useState(0);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    void listFolderSubfolders(folderId, signal)
      .then((res) => {
        if (!signal.aborted) onLoaded(folderId, res.items);
      })
      .catch(() => {
        if (!signal.aborted) setFailed(true);
      });
    return () => controller.abort();
  }, [folderId, attempt, onLoaded]);

  return failed ? (
    <div className="folder-picker-empty" role="alert">
      Couldn’t load subfolders.{' '}
      <button
        type="button"
        className="button"
        aria-label={`Retry loading subfolders of ${name}`}
        onClick={() => {
          setFailed(false);
          setAttempt((n) => n + 1);
        }}
      >
        Retry
      </button>
    </div>
  ) : (
    <div className="folder-picker-empty" role="status">
      Loading subfolders…
    </div>
  );
};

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
  const isAdmin = user?.role === 'admin';
  const canUpload =
    isAdmin || (user?.role === 'contributor' && folders.some((f) => f.is_managed_uploads));

  // Folder / nested subfolder / stack-collapse filter state
  const [selectedFolderId, setSelectedFolderId] = useState<string | null>(prior?.folder ?? null);
  const [selectedPathPrefix, setSelectedPathPrefix] = useState<string | null>(prior?.path ?? null);
  const [collapseStacks, setCollapseStacks] = useState<boolean>(prior?.collapsed ?? true);
  const [favoritesOnly, setFavoritesOnly] = useState(prior?.favorites ?? false);
  const [folderPickerOpen, setFolderPickerOpen] = useState(false);
  const [subfoldersByFolder, setSubfoldersByFolder] = useState<
    Record<string, FolderSubfolderView[]>
  >({});
  const [expandedFolders, setExpandedFolders] = useState<Record<string, boolean>>({});
  const [expandedSubpaths, setExpandedSubpaths] = useState<Record<string, boolean>>({});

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
  const [items, setItems] = useState<TimelineIndex | null>(() => remembered?.items ?? null);
  const [loading, setLoading] = useState(() => !remembered);
  // Which filter the tiles on screen belong to; changes only once that filter's photos show.
  const [shownKey, setShownKey] = useState<string | null>(() => remembered?.key ?? null);
  const [error, setError] = useState<string | null>(null);

  const hasLoadedOnceRef = useRef(Boolean(remembered));
  // The tiles on screen, kept current as soon as they are set (not only after the next render).
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const showItems = useCallback((next: TimelineIndex | null) => {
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
    if (selectedFolderId && !folders.some((f) => f.id === selectedFolderId)) {
      setSelectedFolderId(null);
      setSelectedPathPrefix(null);
    }
  }, [folders, selectedFolderId]);

  // Clear cached subfolder trees whenever library content changes so new directories appear.
  useEffect(() => {
    setSubfoldersByFolder({});
  }, [libraryRevision, userId]);

  const closePicker = useCallback(() => {
    setFolderPickerOpen(false);
    pickerRef.current
      ?.querySelector<HTMLButtonElement>('.folder-picker-trigger')
      ?.focus({ preventScroll: true });
  }, []);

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
        closePicker();
      }
    };
    document.addEventListener('mousedown', onMouseDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onMouseDown);
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
    };
  }, [folderPickerOpen, closePicker]);

  const onSubfoldersLoaded = useCallback((folderId: string, items: FolderSubfolderView[]) => {
    setSubfoldersByFolder((prev) => ({ ...prev, [folderId]: items }));
  }, []);

  const toggleExpandFolder = (folderId: string) => {
    setExpandedFolders((prev) => ({ ...prev, [folderId]: !prev[folderId] }));
  };

  const selectAllFolders = () => {
    setSelectedFolderId(null);
    setSelectedPathPrefix(null);
    closePicker();
  };

  const selectFolder = (folderId: string, pathPrefix: string | null = null) => {
    setSelectedFolderId(folderId);
    setSelectedPathPrefix(pathPrefix);
    closePicker();
  };

  // Load the whole timeline's layout index at once so the scrollbar spans the full library and
  // can be dragged from top to bottom; thumbnails still load only for tiles on screen.
  // On a cold open tiles from disk may already be editable while the server is
  // still sending an older snapshot. Replay only the intervening edits on screen.
  type Change = [ids: string[], patch: Partial<AssetSummary> | 'trash'];
  const duringLoad = useRef<Change[] | null>(null);
  const layoutRequest = useRef<AbortController | null>(null);
  const loadInitial = useCallback(async () => {
    layoutRequest.current?.abort();
    const controller = new AbortController();
    layoutRequest.current = controller;
    const changes: Change[] = [];
    duringLoad.current = changes;
    if (!hasLoadedOnceRef.current) {
      setLoading(true);
    }
    setError(null);
    const cacheKey = viewKey;
    const generation = profileGeneration();
    const isCurrent = () => !controller.signal.aborted && generation === profileGeneration();
    if (rendered.current?.key !== cacheKey) {
      setLoading(true);
      hasLoadedOnceRef.current = false;
      rendered.current = null;
      showItems(null);
      setShownKey(null);
    }
    // On first open the disk copy and the authoritative server response can race.
    // Only accept a disk result for the current request, never over a server result.
    const disk = !hasLoadedOnceRef.current ? readCachedLayout(cacheKey, controller.signal) : null;
    const previous = itemsRef.current;
    const tag = disk
      ? cachedLayoutTag(cacheKey)
      : !previous?.hidden
        ? previous?.layout.cacheTag
        : undefined;
    if (disk) {
      void disk.then((cached) => {
        if (!cached || !isCurrent() || hasLoadedOnceRef.current) return;
        const index = timelineIndex(cached);
        noteCachedLayout(cacheKey, index, cached.cacheTag);
        showItems(index);
        setShownKey(cacheKey);
        setLoading(false);
      });
    }
    try {
      const layout = tag
        ? await getTimelineLayout(params, controller.signal, {
            tag,
            data: disk ?? Promise.resolve(previous?.layout ?? null),
          })
        : await getTimelineLayout(params, controller.signal);
      if (!isCurrent()) return;
      const next = refreshTimeline(itemsRef.current, layout);
      duringLoad.current = null;
      let shown = next;
      for (const [ids, patch] of changes) {
        const revised = patchTimeline(shown, ids, patch, favoritesOnly);
        // An item added to this filter after the snapshot may have no row in it.
        if (revised === 'reload') {
          void loadInitial();
          return;
        }
        shown = revised;
      }
      rendered.current = { key: cacheKey, revision: libraryRevision };
      hasLoadedOnceRef.current = true;
      if (shown !== itemsRef.current) showItems(shown);
      setShownKey(cacheKey);
      // Persist the server result, never an optimistic edit that could still fail.
      const saveLayout = (index: TimelineIndex) => {
        if (cachedLayoutHolds(cacheKey, index)) return;
        void writeCachedLayout(cacheKey, index.layout, index);
      };
      if (!needsTimelinePreviews(next.layout)) {
        saveLayout(next);
        return;
      }
      void getTimelinePlaceholders(params, controller.signal)
        .then((ph) => {
          if (!isCurrent()) return;
          const complete = withTimelinePreviews(next, ph);
          const current = itemsRef.current;
          if (current && complete !== next) {
            showItems(current === next ? complete : withTimelinePreviews(current, ph));
          }
          saveLayout(complete);
        })
        .catch(() => {
          if (isCurrent()) saveLayout(next);
        });
    } catch (err) {
      if (!isCurrent()) return;
      setError(errorMessage(err));
    } finally {
      if (duringLoad.current === changes) duringLoad.current = null;
      if (isCurrent()) {
        setLoading(false);
      }
    }
  }, [params, viewKey, libraryRevision, favoritesOnly, showItems]);

  useEffect(() => {
    void loadInitial();
    return () => {
      layoutRequest.current?.abort();
    };
  }, [loadInitial]);

  // The header can change height while the memories strip loads. Restore by
  // visible photo, retaining only one ID and a pixel offset between views.
  const scopeRef = useRef<{ key: string; bookmark: GridBookmark }>({
    key: viewKey,
    bookmark: prior?.bookmark ?? { top: 0, anchor: null },
  });
  if (scopeRef.current.key !== viewKey) {
    scopeRef.current = { key: viewKey, bookmark: { top: 0, anchor: null } };
  }
  const bookmark = scopeRef.current.bookmark;
  const visible = shownKey === viewKey ? items : null;
  const totalCount = visible?.ids.length ?? 0;
  useEffect(() => {
    lastScope = {
      user: userId,
      folder: selectedFolderId,
      path: selectedPathPrefix,
      collapsed: collapseStacks,
      favorites: favoritesOnly,
      bookmark,
    };
  }, [userId, selectedFolderId, selectedPathPrefix, collapseStacks, favoritesOnly, bookmark]);
  useEffect(() => {
    if (
      !visible ||
      loading ||
      error ||
      rendered.current?.key !== viewKey ||
      rendered.current.revision !== libraryRevision
    )
      return;
    lastTimeline =
      typeof WeakRef === 'undefined'
        ? null
        : new WeakRef({ key: viewKey, revision: libraryRevision, items: visible });
  }, [error, visible, libraryRevision, loading, viewKey]);

  const applyChanges = useCallback(
    (ids: string[], patch: Partial<AssetSummary> | 'trash') => {
      duringLoad.current?.push([ids, patch]);
      const current = itemsRef.current;
      if (!current) return;
      const next = patchTimeline(current, ids, patch, favoritesOnly);
      if (next === 'reload') void loadInitial();
      else if (next !== current) showItems(next);
    },
    [favoritesOnly, loadInitial, showItems],
  );

  const handleAssetUpdated = useCallback(
    (id: string, patch: Partial<AssetSummary>) => {
      applyChanges([id], patch);
    },
    [applyChanges],
  );
  // The grid unsubscribes when the last favorite leaves, but the viewer
  // can stay open and a rejected save can still restore the tile.
  useEffect(() => {
    if (totalCount > 0 && visible) return;
    const stop = subscribeAssetPatches(handleAssetUpdated);
    const stopBatches = subscribeFavoriteBatches((ids, favorite) =>
      applyChanges(ids, { is_favorite: favorite }),
    );
    return () => {
      stop();
      stopBatches();
    };
  }, [totalCount, visible, handleAssetUpdated, applyChanges]);

  const handleAssetsTrashed = useCallback(
    (ids: string[]) => applyChanges(ids, 'trash'),
    [applyChanges],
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
    if (loading || !visible) return '\u00A0';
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
    visible,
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
                <Star size={14} fill={favoritesOnly ? 'currentColor' : 'none'} />
              </button>
              <div
                className="folder-picker-wrap"
                ref={pickerRef}
                onBlur={(event) => {
                  if (
                    event.relatedTarget instanceof Node &&
                    !event.currentTarget.contains(event.relatedTarget)
                  )
                    setFolderPickerOpen(false);
                }}
              >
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
                              (subs ? (
                                renderSubfolderTree(folder.id, subs)
                              ) : (
                                <SubfolderRequest
                                  key={libraryRevision}
                                  folderId={folder.id}
                                  name={folder.name}
                                  onLoaded={onSubfoldersLoaded}
                                />
                              ))}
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

      {!selectedFolder && !favoritesOnly && !loading && totalCount > 0 && <OnThisDay />}

      {loading || (!visible && !error) ? (
        <div className="view-loading" role="status">
          Loading timeline…
        </div>
      ) : visible && totalCount > 0 ? (
        <JustifiedTimeline
          key={viewKey}
          assets={visible}
          bookmark={bookmark}
          favoritesOnly={favoritesOnly}
          stacksCollapsed={collapseStacks}
          showScrollDate
          scrollResetKey={shownKey}
          onAssetsUpdated={applyChanges}
          onAssetUpdated={handleAssetUpdated}
          onAssetsTrashed={handleAssetsTrashed}
        />
      ) : error &&
        (folders.length > 0 || selectedFolderId || favoritesOnly) ? null : favoritesOnly ? (
        <EmptyState
          icon={<Star size={28} strokeWidth={1.3} />}
          title="No favorites yet"
          description="Tap the star on a photo to add it to your favorites."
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
          title={isAdmin ? 'No watched folders yet' : 'No folders shared with you yet'}
          description={
            isAdmin
              ? 'Add a folder in Settings or upload photos.'
              : 'Ask an administrator to give your profile access to a folder.'
          }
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
              {isAdmin && (
                <button
                  type="button"
                  className="button"
                  onClick={() => setActiveNav('settings', 'folders')}
                >
                  <FolderPlus size={14} />
                  Add a watched folder in Settings
                </button>
              )}
            </>
          }
        />
      ) : (
        <EmptyState
          icon={<Images size={28} strokeWidth={1.3} />}
          title="No media indexed yet"
          description={
            isAdmin
              ? 'Upload photos or scan a folder in Settings.'
              : canUpload
                ? 'Upload photos to get started.'
                : 'Photos will appear here once a shared folder is scanned.'
          }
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
