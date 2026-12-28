import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  FolderHeart,
  Pencil,
  Plus,
  Share2,
  Trash2,
  X,
  FolderOutput,
  Play,
} from 'lucide-react';
import {
  ApiClientError,
  createAlbum,
  deleteAlbum,
  getAlbumDetail,
  listAlbums,
  listShareableUsers,
  mediaThumbUrl,
  removeAlbumAssets,
  replaceAlbumShares,
  updateAlbum,
} from '../../lib/api';
import {
  patchTimeline,
  timelineIndex,
  validLayout,
  type GridSource,
} from '../../lib/timelineIndex';
import { observeAssetsTrashed } from '../../lib/assetPatches';
import { cycleDialogTab, dialogTriggerProps, focusDialog } from '../../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatRelativeTime, plural } from '../../lib/format';
import { confirmAction, notifyError, notifySuccess } from '../../store/feedback';
import { errorMessage, useAppStore } from '../../store/useAppStore';
import type {
  AlbumDetail,
  AlbumShareInput,
  AlbumSharePermission,
  AlbumSortOrder,
  AlbumSummary,
  AssetSummary,
  ShareableUser,
} from '../../types/api';
import { AlbumLinkSection } from '../AlbumLinkSection';
import { canExportToFolder, exportPhotosToFolder } from '../../lib/exportPhotos';
import { playSlideshow } from '../Slideshow';
import { SmartAlbumsSection } from '../SmartAlbums';
import { Dropdown } from '../Dropdown';
import { JustifiedTimeline } from '../JustifiedTimeline';
import { openContextMenu } from '../PhotoMenu';
import { Badge, EmptyState, ViewHeader } from '../ui';

const SORT_ORDER_OPTIONS: ReadonlyArray<readonly [AlbumSortOrder, string]> = [
  ['capture_desc', 'Newest First'],
  ['capture_asc', 'Oldest First'],
  ['added_desc', 'Recently Added'],
  ['custom', 'Custom Order'],
];

const SHARE_PERM_OPTIONS: ReadonlyArray<readonly [AlbumSharePermission, string]> = [
  ['view', 'Can View'],
  ['contribute', 'Can Contribute'],
];

function useAlbumDialog(
  kind: 'create' | 'edit' | 'share' | null,
  busy: boolean,
  onClose: () => void,
) {
  const modalBusyRef = useRef(busy);
  modalBusyRef.current = busy;
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  const dialogRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!kind) return;
    const restoreFocus = focusDialog(
      dialogRef.current,
      kind === 'share' ? 'button' : 'input[type="text"]',
    );
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer)) return;
      cycleDialogTab(event, dialogRef.current);
      if (event.key === 'Escape' && !modalBusyRef.current) {
        event.preventDefault();
        event.stopPropagation();
        closeRef.current();
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
      restoreFocus();
    };
  }, [kind]);
  return dialogRef;
}

type AlbumState = Omit<AlbumDetail, 'assets'> & { grid: GridSource };

function patchAlbum(
  state: AlbumState | null,
  ids: string[],
  patch: Partial<AssetSummary> | 'trash',
): AlbumState | null {
  if (!state) return null;
  let grid: GridSource;
  if (Array.isArray(state.grid)) {
    const changed = new Set(ids);
    grid =
      patch === 'trash'
        ? state.grid.filter((item) => !changed.has(item.id))
        : state.grid.map((item) => (changed.has(item.id) ? { ...item, ...patch } : item));
  } else {
    const next = patchTimeline(state.grid, ids, patch);
    if (next === 'reload' || next === state.grid) return state;
    grid = next;
  }
  const count = Array.isArray(grid) ? grid.length : grid.ids.length;
  return { ...state, grid, album: { ...state.album, asset_count: count } };
}

function hasSlideshowPhotos(grid: GridSource): boolean {
  if (Array.isArray(grid)) return grid.some((item) => item.kind !== 'video');
  const { layout, positions } = grid;
  return grid.ids.some((_, i) => layout.kind_names[layout.kinds[positions?.[i] ?? i]] !== 'video');
}

function albumIds(grid: GridSource, photosOnly = false): string[] {
  if (Array.isArray(grid))
    return grid.filter((item) => !photosOnly || item.kind !== 'video').map((item) => item.id);
  if (!photosOnly) return grid.ids;
  const { layout, positions } = grid;
  return grid.ids.filter(
    (_, i) => layout.kind_names[layout.kinds[positions?.[i] ?? i]] !== 'video',
  );
}

export const AlbumsView: React.FC = () => {
  const user = useAppStore((s) => s.user);
  const searchQuery = useAppStore((s) => s.searchQuery);
  const libraryRevision = useAppStore((s) => s.libraryRevision);

  const canCreate = user?.role === 'admin' || user?.role === 'contributor';

  const [items, setItems] = useState<AlbumSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Selected album detail state
  const [selectedAlbumId, setSelectedAlbumId] = useState<string | null>(null);
  // New album modal
  const [createOpen, setCreateOpen] = useState(false);
  const [newTitle, setNewTitle] = useState('');
  const [newDesc, setNewDesc] = useState('');
  const [creating, setCreating] = useState(false);

  const [failedCovers, setFailedCovers] = useState<Set<string>>(() => new Set());

  const listRequest = useRef<AbortController | null>(null);
  const mounted = useRef(false);

  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      listRequest.current?.abort();
    };
  }, []);
  const hasLoadedOnceRef = useRef(false);

  const loadList = useCallback(async () => {
    if (!mounted.current) return;
    listRequest.current?.abort();
    const controller = new AbortController();
    listRequest.current = controller;
    if (!hasLoadedOnceRef.current) {
      setLoading(true);
    }
    setError(null);
    try {
      const res = await listAlbums(controller.signal);
      if (controller.signal.aborted) return;
      hasLoadedOnceRef.current = true;
      setItems(res.items);
    } catch (err) {
      if (controller.signal.aborted) return;
      setError(errorMessage(err));
    } finally {
      if (!controller.signal.aborted) {
        listRequest.current = null;
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void loadList();
  }, [loadList, libraryRevision]);
  // Photos trashed in place (an album's grid, the viewer) change counts and covers.
  useEffect(() => observeAssetsTrashed(() => void loadList()), [loadList]);

  // An album opens at the top; Back returns to where the album list was scrolled.
  const sourceId = useRef<string | null>(null);
  const sourceButton = useRef<HTMLButtonElement>(null);
  const listScrollTopRef = useRef(0);
  const openAlbum = (albumId: string) => {
    listScrollTopRef.current = document.querySelector('.content-viewport')?.scrollTop ?? 0;
    sourceId.current = albumId;
    setSelectedAlbumId(albumId);
  };
  useLayoutEffect(() => {
    const viewport = document.querySelector('.content-viewport');
    if (viewport) viewport.scrollTop = selectedAlbumId ? 0 : listScrollTopRef.current;
    if (!selectedAlbumId) sourceButton.current?.focus({ preventScroll: true });
  }, [selectedAlbumId]);

  const dialogRef = useAlbumDialog(createOpen ? 'create' : null, creating, () =>
    setCreateOpen(false),
  );

  const forgetAlbum = useCallback(
    (id: string) => {
      setItems((prev) => prev.filter((item) => item.id !== id));
      if (listRequest.current) void loadList();
    },
    [loadList],
  );

  const handleCreateAlbum = async (e: React.FormEvent) => {
    e.preventDefault();
    // Enter in the title box can submit again while the first request is still running.
    if (creating) return;
    const title = newTitle.trim();
    if (!title) {
      notifyError(new Error('Album title is required.'));
      return;
    }
    setCreating(true);
    try {
      const created = await createAlbum({
        title,
        description: newDesc.trim() || null,
      });
      setItems((prev) => [created, ...prev.filter((item) => item.id !== created.id)]);
      if (listRequest.current) void loadList();
      setCreateOpen(false);
      setNewTitle('');
      setNewDesc('');
      notifySuccess(`Created album "${created.title}"`);
    } catch (err) {
      notifyError(err, 'Could not create album');
    } finally {
      setCreating(false);
    }
  };

  if (selectedAlbumId) {
    return (
      <AlbumPanel
        key={selectedAlbumId}
        selectedAlbumId={selectedAlbumId}
        canCreate={canCreate}
        loadList={loadList}
        onBack={() => setSelectedAlbumId((id) => (id === selectedAlbumId ? null : id))}
        onUnavailable={forgetAlbum}
        onUpdated={(updated) => {
          setItems((prev) => prev.map((a) => (a.id === updated.id ? updated : a)));
          if (listRequest.current) void loadList();
        }}
      />
    );
  }

  const query = searchQuery.trim().toLowerCase();
  const visible = query
    ? items.filter(
        (a) =>
          a.title.toLowerCase().includes(query) || a.description?.toLowerCase().includes(query),
      )
    : items;

  return (
    <div>
      <ViewHeader
        title="Albums"
        subtitle={
          loading && items.length === 0
            ? '\u00A0'
            : `${plural(items.length, 'album')} owned or shared with you`
        }
        actions={
          canCreate ? (
            <button
              type="button"
              className="button button-primary"
              {...dialogTriggerProps}
              onClick={() => setCreateOpen(true)}
            >
              <Plus size={14} />
              <span>New Album</span>
            </button>
          ) : undefined
        }
      />

      {error && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{error}</span>
          <button type="button" className="button" onClick={() => void loadList()}>
            Retry
          </button>
        </div>
      )}

      <SmartAlbumsSection />

      {loading ? (
        <div className="view-loading" role="status">
          Loading albums…
        </div>
      ) : visible.length > 0 ? (
        <div className="album-grid">
          {visible.map((album) => (
            <button
              key={album.id}
              ref={sourceId.current === album.id ? sourceButton : undefined}
              type="button"
              className="album-card"
              onClick={() => openAlbum(album.id)}
              onContextMenu={(e) => {
                const canDelete = user?.role === 'admin' || album.owner_user_id === user?.id;
                openContextMenu(e, [
                  {
                    id: 'alb-open',
                    label: 'Open Album',
                    icon: <FolderHeart size={14} />,
                    onSelect: () => openAlbum(album.id),
                  },
                  ...(canDelete
                    ? [
                        { type: 'separator' as const, id: 'alb-sep-del' },
                        {
                          id: 'alb-delete',
                          label: 'Delete Album',
                          icon: <Trash2 size={14} />,
                          danger: true,
                          onSelect: async () => {
                            const ok = await confirmAction(
                              `Delete album "${album.title}"?`,
                              'Delete Album',
                              'This deletes the album only. Photos and videos inside remain in your library.',
                            );
                            if (!ok) return;
                            try {
                              await deleteAlbum(album.id);
                              forgetAlbum(album.id);
                              notifySuccess(`Deleted album "${album.title}"`);
                            } catch (err) {
                              notifyError(err, 'Could not delete album');
                            }
                          },
                        },
                      ]
                    : []),
                ]);
              }}
            >
              <div className="album-cover">
                {album.cover_asset_id && !failedCovers.has(album.cover_asset_id) ? (
                  <img
                    src={mediaThumbUrl(album.cover_asset_id)}
                    alt={album.title}
                    loading="lazy"
                    decoding="async"
                    onError={() => {
                      const cid = album.cover_asset_id!;
                      setFailedCovers((prev) => {
                        if (prev.has(cid)) return prev;
                        const next = new Set(prev);
                        next.add(cid);
                        return next;
                      });
                    }}
                  />
                ) : (
                  <FolderHeart size={32} strokeWidth={1.2} />
                )}
              </div>
              <div className="card-body stack" style={{ width: '100%', gap: 6 }}>
                <div className="row" style={{ justifyContent: 'space-between' }}>
                  <strong style={{ fontSize: 13 }}>{album.title}</strong>
                  <Badge>{plural(album.asset_count, 'item')}</Badge>
                </div>
                {album.description && (
                  <div className="view-subtitle" style={{ marginTop: 0 }}>
                    {album.description}
                  </div>
                )}
                <div className="view-subtitle" style={{ marginTop: 0 }}>
                  Updated {formatRelativeTime(album.updated_at_ms)}
                </div>
              </div>
            </button>
          ))}
        </div>
      ) : items.length > 0 && searchQuery.trim() ? (
        <EmptyState
          icon={<FolderHeart size={28} strokeWidth={1.3} />}
          title={`No albums match "${searchQuery.trim()}"`}
          description="Try another name."
        />
      ) : (
        <EmptyState
          icon={<FolderHeart size={28} strokeWidth={1.3} />}
          title="No albums yet"

          actions={
            canCreate ? (
              <button
                type="button"
                className="button button-primary"
                {...dialogTriggerProps}
                onClick={() => setCreateOpen(true)}
              >
                <Plus size={14} />
                <span>New Album</span>
              </button>
            ) : undefined
          }
        />
      )}

      {createOpen && (
        <div
          className="modal-backdrop"
          ref={dialogRef}
          tabIndex={-1}
          role="dialog"
          aria-modal="true"
          aria-label="New album"
          onClick={() => {
            if (!creating) setCreateOpen(false);
          }}
        >
          <form
            className="panel upload-modal stack"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleCreateAlbum(e)}
          >
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <strong style={{ fontSize: 15 }}>New Album</strong>
              <button
                type="button"
                className="icon-button"
                aria-label="Close new album modal"
                disabled={creating}
                onClick={() => setCreateOpen(false)}
              >
                <X size={16} />
              </button>
            </div>
            <label className="settings-field">
              <span>Title</span>
              <input
                className="text-input"
                type="text"
                placeholder="e.g. Summer Vacation"
                aria-label="New album title"
                value={newTitle}
                onChange={(e) => setNewTitle(e.target.value)}
              />
            </label>
            <label className="settings-field">
              <span>Description</span>
              <textarea
                className="text-input"
                rows={2}
                placeholder="Optional description"
                aria-label="New album description"
                value={newDesc}
                onChange={(e) => setNewDesc(e.target.value)}
              />
            </label>
            <div className="confirm-actions">
              <button
                type="button"
                className="button"
                disabled={creating}
                onClick={() => setCreateOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" className="button button-primary" disabled={creating}>
                {creating ? 'Creating…' : 'Create Album'}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
};

// Keep the large grid in the mounted detail panel. Returning to Albums drops both the
// grid and any previous render of it, even when the list receives no further updates.
function AlbumPanel({
  selectedAlbumId,
  canCreate,
  loadList,
  onBack,
  onUnavailable,
  onUpdated,
}: {
  selectedAlbumId: string;
  canCreate: boolean;
  loadList: () => Promise<void>;
  onBack: () => void;
  onUnavailable: (id: string) => void;
  onUpdated: (album: AlbumSummary) => void;
}) {
  const libraryRevision = useAppStore((s) => s.libraryRevision);
  const backButton = useRef<HTMLButtonElement>(null);
  const [detail, setDetail] = useState<AlbumState | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  // Edit album modal
  const [editOpen, setEditOpen] = useState(false);
  const [editTitle, setEditTitle] = useState('');
  const [editDesc, setEditDesc] = useState('');
  const [editSort, setEditSort] = useState<AlbumSortOrder>('capture_desc');
  const [savingEdit, setSavingEdit] = useState(false);

  // Share modal
  const [shareOpen, setShareOpen] = useState(false);
  const [shareableUsers, setShareableUsers] = useState<ShareableUser[]>([]);
  const [shareLoading, setShareLoading] = useState(false);
  const [shareLoaded, setShareLoaded] = useState(false);
  const [shareMap, setShareMap] = useState<Record<string, AlbumSharePermission | 'none'>>({});
  const [savingShares, setSavingShares] = useState(false);
  const [shareError, setShareError] = useState<string | null>(null);
  const detailRequest = useRef<AbortController | null>(null);
  const shareRequest = useRef<AbortController | null>(null);
  const activeAlbum = useRef<string | null>(null);
  const missingFromList = useRef(false);
  useLayoutEffect(() => {
    activeAlbum.current = selectedAlbumId;
    backButton.current?.focus({ preventScroll: true });
    return () => {
      activeAlbum.current = null;
      detailRequest.current?.abort();
      shareRequest.current?.abort();
    };
  }, [selectedAlbumId]);
  useEffect(() => {
    if (!shareOpen) shareRequest.current?.abort();
  }, [shareOpen]);

  const loadDetail = useCallback(
    async (albumId: string) => {
      if (activeAlbum.current !== albumId) return;
      detailRequest.current?.abort();
      const controller = new AbortController();
      detailRequest.current = controller;
      setDetailLoading(true);
      setDetailError(null);
      try {
        const res = await getAlbumDetail(albumId, controller.signal);
        if (controller.signal.aborted) return;
        const { album, permission, shares } = res;
        if (
          album.id !== albumId ||
          ('layout' in res ? !validLayout(res.layout) : !Array.isArray(res.assets))
        )
          throw new Error('The album could not be read. Try again.');
        const grid = 'layout' in res ? timelineIndex(res.layout) : res.assets;
        setDetail({ album, permission, shares, grid });
        if (missingFromList.current) {
          missingFromList.current = false;
          void loadList();
        }
      } catch (err) {
        if (controller.signal.aborted) return;
        if (err instanceof ApiClientError && [401, 403, 404].includes(err.status)) {
          setDetail(null);
          setShareOpen(false);
          setEditOpen(false);
          missingFromList.current = true;
          onUnavailable(albumId);
        }
        setDetailError(errorMessage(err));
      } finally {
        if (!controller.signal.aborted) {
          detailRequest.current = null;
          setDetailLoading(false);
        }
      }
    },
    [onUnavailable, loadList],
  );

  useEffect(() => {
    void loadDetail(selectedAlbumId);
  }, [selectedAlbumId, loadDetail, libraryRevision]);

  const dialogRef = useAlbumDialog(
    editOpen ? 'edit' : shareOpen ? 'share' : null,
    savingEdit || savingShares,
    () => {
      setEditOpen(false);
      setShareOpen(false);
    },
  );

  const openEditModal = () => {
    if (!detail) return;
    setEditTitle(detail.album.title);
    setEditDesc(detail.album.description ?? '');
    setEditSort((detail.album.sort_order as AlbumSortOrder) || 'capture_desc');
    setEditOpen(true);
  };

  const handleSaveEdit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!detail || savingEdit) return;
    const title = editTitle.trim();
    if (!title) {
      notifyError(new Error('Album title is required.'));
      return;
    }
    setSavingEdit(true);
    try {
      const updated = await updateAlbum(detail.album.id, {
        title,
        // An empty string clears it (null would mean "leave unchanged").
        description: editDesc.trim(),
        sort_order: editSort,
      });
      const sortChanged = detail.album.sort_order !== updated.sort_order;
      setDetail((prev) => (prev?.album.id === updated.id ? { ...prev, album: updated } : prev));
      onUpdated(updated);
      setEditOpen(false);
      // The photos come back in the new order only from the server.
      if (sortChanged || detailRequest.current) void loadDetail(updated.id);
      notifySuccess(`Updated album "${updated.title}"`);
    } catch (err) {
      notifyError(err, 'Could not update album');
    } finally {
      setSavingEdit(false);
    }
  };

  const handleDeleteAlbum = async () => {
    if (!detail) return;
    const ok = await confirmAction(
      `Delete album "${detail.album.title}"?`,
      'Delete Album',
      'This deletes the album only. Photos and videos inside remain in your library.',
    );
    if (!ok) return;
    try {
      await deleteAlbum(detail.album.id);
      onUnavailable(detail.album.id);
      notifySuccess(`Deleted album "${detail.album.title}"`);
      onBack();
    } catch (err) {
      notifyError(err, 'Could not delete album');
    }
  };

  const handleOpenShareModal = async () => {
    if (!detail) return;
    const targetDetail = detail;
    shareRequest.current?.abort();
    const controller = new AbortController();
    shareRequest.current = controller;
    setShareError(null);
    setShareableUsers([]);
    // Start empty: until this album's people load, Save must not send another album's list
    // (or an empty one, which would remove every share).
    setShareMap({});
    setShareLoaded(false);
    setShareOpen(true);
    setShareLoading(true);
    try {
      const users = await listShareableUsers(controller.signal);
      if (controller.signal.aborted) return;
      const filtered = users.filter((u) => u.id !== targetDetail.album.owner_user_id);
      setShareableUsers(filtered);
      const nextMap: Record<string, AlbumSharePermission | 'none'> = {};
      for (const u of filtered) {
        const existing = targetDetail.shares.find((s) => s.user_id === u.id);
        nextMap[u.id] = existing ? existing.permission : 'none';
      }
      setShareMap(nextMap);
      setShareLoaded(true);
    } catch (err) {
      if (controller.signal.aborted) return;
      setShareError(errorMessage(err));
    } finally {
      if (!controller.signal.aborted) {
        shareRequest.current = null;
        setShareLoading(false);
      }
    }
  };

  const handleSaveShares = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!detail || !shareLoaded || savingShares) return;
    setSavingShares(true);
    const payload: AlbumShareInput[] = Object.entries(shareMap)
      .filter((entry): entry is [string, AlbumSharePermission] => entry[1] !== 'none')
      .map(([user_id, permission]) => ({ user_id, permission }));

    try {
      const nextShares = await replaceAlbumShares(detail.album.id, payload);
      setDetail((prev) =>
        prev?.album.id === detail.album.id ? { ...prev, shares: nextShares } : prev,
      );
      if (detailRequest.current) void loadDetail(detail.album.id);
      setShareOpen(false);
      notifySuccess('Updated album sharing');
    } catch (err) {
      notifyError(err, 'Could not update album sharing');
    } finally {
      setSavingShares(false);
    }
  };

  const handleRemoveAssetsFromAlbum = async (assetIds: string[]) => {
    if (!detail || !assetIds.length) return { removed_count: 0, processed: 0, failure: undefined };
    const albumId = detail.album.id;
    try {
      const res = await removeAlbumAssets(albumId, assetIds);
      if (res.removed_count === assetIds.length && activeAlbum.current === albumId) {
        setDetail((prev) => patchAlbum(prev, assetIds, 'trash'));
      }
      return res;
    } finally {
      // A later batch can fail after earlier writes. Refresh only the affected view.
      void loadList();
      void loadDetail(albumId);
    }
  };

  const handleDetailAssetsUpdated = useCallback((ids: string[], patch: Partial<AssetSummary>) => {
    setDetail((prev) => patchAlbum(prev, ids, patch));
  }, []);
  const handleDetailAssetUpdated = useCallback(
    (id: string, patch: Partial<AssetSummary>) => {
      handleDetailAssetsUpdated([id], patch);
    },
    [handleDetailAssetsUpdated],
  );

  const handleDetailAssetsTrashed = useCallback((assetIds: string[]) => {
    setDetail((prev) => patchAlbum(prev, assetIds, 'trash'));
  }, []);

  const canManage = canCreate && (detail?.permission === 'owner' || detail?.permission === 'admin');
  const canContribute = canCreate && (canManage || detail?.permission === 'contribute');

  return (
    <div>
      <div style={{ marginBottom: 14 }}>
        <button type="button" className="button button-quiet" ref={backButton} onClick={onBack}>
          <ArrowLeft size={14} />
          <span>Back to Albums</span>
        </button>
      </div>

      {detailError && (
        <div className="error-banner error-banner-dismissible" role="alert">
          <span>{detailError}</span>
          <button type="button" className="button" onClick={() => void loadDetail(selectedAlbumId)}>
            Retry
          </button>
        </div>
      )}
      {detailLoading && !detail ? (
        <div className="view-loading" role="status">
          Loading album…
        </div>
      ) : detail ? (
        <>
          <ViewHeader
            title={detail.album.title}
            subtitle={[
              plural(detail.album.asset_count, 'item'),
              detail.album.description,
              detail.shares.length > 0
                ? `Shared with ${plural(detail.shares.length, 'person', 'people')}`
                : null,
            ]
              .filter(Boolean)
              .join(' · ')}
            actions={
              <>
                {hasSlideshowPhotos(detail.grid) && (
                  <button
                    type="button"
                    className="button"
                    {...dialogTriggerProps}
                    onClick={() => playSlideshow(albumIds(detail.grid, true), detail.album.title)}
                  >
                    <Play size={14} />
                    <span>Slideshow</span>
                  </button>
                )}
                {detail.album.asset_count > 0 && canExportToFolder() && (
                  <button
                    type="button"
                    className="button"
                    onClick={() =>
                      void exportPhotosToFolder(albumIds(detail.grid), detail.album.title)
                    }
                  >
                    <FolderOutput size={14} />
                    <span>Export</span>
                  </button>
                )}
                {canManage ? (
                  <>
                    <button
                      type="button"
                      className="button"
                      {...dialogTriggerProps}
                      onClick={() => void handleOpenShareModal()}
                    >
                      <Share2 size={14} />
                      <span>Share</span>
                    </button>
                    <button
                      type="button"
                      className="button"
                      {...dialogTriggerProps}
                      onClick={openEditModal}
                    >
                      <Pencil size={14} />
                      <span>Edit Album</span>
                    </button>
                    <button
                      type="button"
                      className="button button-danger-quiet"
                      onClick={() => void handleDeleteAlbum()}
                    >
                      <Trash2 size={14} />
                      <span>Delete Album</span>
                    </button>
                  </>
                ) : (
                  <Badge>{detail.permission}</Badge>
                )}
              </>
            }
          />

          {detail.album.asset_count > 0 ? (
            <JustifiedTimeline
              assets={detail.grid}
              onAlbumAdded={loadList}
              onAssetUpdated={handleDetailAssetUpdated}
              onAssetsUpdated={handleDetailAssetsUpdated}
              onAssetsTrashed={handleDetailAssetsTrashed}
              onRemoveFromAlbum={canContribute ? handleRemoveAssetsFromAlbum : undefined}
            />
          ) : (
            <EmptyState
              icon={<FolderHeart size={28} strokeWidth={1.3} />}
              title="This album is empty"
              description="Add photos from the Timeline."
            />
          )}
        </>
      ) : null}

      {editOpen && (
        <div
          className="modal-backdrop"
          ref={dialogRef}
          tabIndex={-1}
          role="dialog"
          aria-modal="true"
          aria-label="Edit album"
          onClick={() => {
            if (!savingEdit) setEditOpen(false);
          }}
        >
          <form
            className="panel upload-modal stack"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleSaveEdit(e)}
          >
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <strong style={{ fontSize: 15 }}>Edit Album</strong>
              <button
                type="button"
                className="icon-button"
                aria-label="Close edit album"
                disabled={savingEdit}
                onClick={() => setEditOpen(false)}
              >
                <X size={16} />
              </button>
            </div>
            <label className="settings-field">
              <span>Title</span>
              <input
                className="text-input"
                type="text"
                aria-label="Album title"
                value={editTitle}
                onChange={(e) => setEditTitle(e.target.value)}
              />
            </label>
            <label className="settings-field">
              <span>Description</span>
              <textarea
                className="text-input"
                rows={2}
                aria-label="Album description"
                value={editDesc}
                onChange={(e) => setEditDesc(e.target.value)}
              />
            </label>
            <div className="settings-field">
              <span>Sort Order</span>
              <Dropdown
                label="Album sort order"
                value={editSort}
                options={SORT_ORDER_OPTIONS}
                onChange={setEditSort}
              />
            </div>
            <div className="confirm-actions">
              <button
                type="button"
                className="button"
                disabled={savingEdit}
                onClick={() => setEditOpen(false)}
              >
                Cancel
              </button>
              <button type="submit" className="button button-primary" disabled={savingEdit}>
                {savingEdit ? 'Saving…' : 'Save Changes'}
              </button>
            </div>
          </form>
        </div>
      )}

      {shareOpen && (
        <div
          className="modal-backdrop"
          ref={dialogRef}
          tabIndex={-1}
          role="dialog"
          aria-modal="true"
          aria-label="Share album"
          onClick={() => {
            if (!savingShares) setShareOpen(false);
          }}
        >
          <form
            className="panel share-modal stack"
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleSaveShares(e)}
          >
            <div className="row" style={{ justifyContent: 'space-between' }}>
              <strong style={{ fontSize: 15 }}>Share “{detail?.album.title}”</strong>
              <button
                type="button"
                className="icon-button"
                aria-label="Close share dialog"
                disabled={savingShares}
                onClick={() => setShareOpen(false)}
              >
                <X size={16} />
              </button>
            </div>
            {detail && <AlbumLinkSection albumId={detail.album.id} />}

            <strong style={{ fontSize: 13 }}>Share with people who have an account</strong>
            <div className="view-subtitle" style={{ marginTop: 0 }}>
              Shared users only see items inside folders they have permission to access.
            </div>

            {shareLoading ? (
              <div className="view-loading" style={{ padding: '20px 0' }} role="status">
                Loading users…
              </div>
            ) : shareError ? (
              <div role="alert" className="error-banner error-banner-dismissible">
                <span>{shareError}</span>
                <button
                  type="button"
                  className="button"
                  onClick={() => void handleOpenShareModal()}
                >
                  Retry
                </button>
              </div>
            ) : shareableUsers.length === 0 ? (
              <div className="view-subtitle">No other users available to share with.</div>
            ) : (
              <div className="stack" style={{ gap: 8 }}>
                {shareableUsers.map((u) => {
                  const perm = shareMap[u.id] ?? 'none';
                  const isShared = perm !== 'none';
                  return (
                    <div
                      key={u.id}
                      className="row"
                      style={{
                        justifyContent: 'space-between',
                        flexWrap: 'wrap',
                        gap: 8,
                        padding: '8px 10px',
                        border: '1px solid var(--border)',
                        borderRadius: 6,
                        background: '#1e1e1e',
                      }}
                    >
                      <label
                        className="row"
                        style={{ cursor: 'pointer', gap: 8, minWidth: 0, flex: '1 1 130px' }}
                      >
                        <input
                          type="checkbox"
                          checked={isShared}
                          aria-label={`Share with ${u.display_name}`}
                          onChange={(e) =>
                            setShareMap((prev) => ({
                              ...prev,
                              [u.id]: e.target.checked ? 'view' : 'none',
                            }))
                          }
                        />
                        <span
                          style={{
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {u.display_name}
                        </span>
                      </label>
                      {isShared && (
                        <div style={{ minWidth: 135, maxWidth: '100%' }}>
                          <Dropdown
                            label={`Permission for ${u.display_name}`}
                            value={perm}
                            options={SHARE_PERM_OPTIONS}
                            onChange={(next) => setShareMap((prev) => ({ ...prev, [u.id]: next }))}
                          />
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}

            <div className="confirm-actions">
              <button
                type="button"
                className="button"
                disabled={savingShares}
                onClick={() => setShareOpen(false)}
              >
                Cancel
              </button>
              <button
                type="submit"
                className="button button-primary"
                disabled={savingShares || shareLoading || !shareLoaded}
              >
                {savingShares ? 'Saving…' : 'Save Shares'}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
