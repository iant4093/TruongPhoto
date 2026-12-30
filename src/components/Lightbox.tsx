import { observeVisibility, pageHidden } from '../lib/pageVisibility';
import { profileGeneration } from '../lib/profileCache';
import { notifyTrashed } from '../lib/trashFeedback';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  ChevronLeft,
  ChevronRight,
  Download,
  Info,
  Layers,
  Play,
  Share2,
  Star,
  Trash2,
  Unlink,
  X,
  ZoomIn,
  MoreHorizontal,
} from 'lucide-react';
import {
  ApiClientError,
  getAssetDetail,
  mediaLiveVideoUrl,
  mediaDownloadUrl,
  mediaOriginalUrl,
  mediaThumbUrl,
  removeFromStack,
  setStackCover,
  trashAssets,
  triggerAssetDownload,
} from '../lib/api';
import { cycleDialogTab, focusDialog } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import {
  subscribeAssetPatches,
  subscribeFavoriteBatches,
  publishAssetsTrashed,
} from '../lib/assetPatches';
import { pendingFavorite, togglePhotoFavorite } from '../lib/favoriteEdits';
import { formatDateTime } from '../lib/format';
import { isTauri } from '../lib/tauri';
import { notifyError, notifyInfo, notifySuccess, useFeedback } from '../store/feedback';
import { errorMessage, useAppStore } from '../store/useAppStore';
import type { AssetDetail } from '../types/api';
import {
  canUseNativeWebShare,
  clearLightboxCaches,
  decodedUrlSet,
  detailCache,
  formatStackVersionLabel,
  getCachedDetail,
  preloadPreviewUrl,
  previewUrlFor,
  releasePreviewImages,
  releasePreview,
  readIsMobileViewport,
  setCachedDetail,
  sizedPreviewUrl,
  SLIDE_TRANSITION_MS,
  touchDistance,
  viewerThumbUrl,
} from './lightbox/lightboxCache';
import { AssetInspector } from './AssetInspector';
import { useActionMenu } from './useActionMenu';
import { LightboxActionsMenu } from './lightbox/LightboxActionsMenu';
import { openContextMenu, useContextMenuStore } from './PhotoMenu';
import { VideoPlayer } from './VideoPlayer';
import { WindowsCaptionButtons, isWindowsPlatform } from './WindowControls';

const showWindowsCaption = isTauri() && isWindowsPlatform();
const ZERO_PAN = { x: 0, y: 0 };
const INFO_SHEET_EXIT_MS = 220;

/**
 * Size of the photo drawn inside an image box that fills the stage (`object-fit: contain`),
 * ignoring the zoom transform. Falls back to the box before the image has loaded.
 */
function fittedImageSize(img: HTMLImageElement): { width: number; height: number } {
  const boxW = img.offsetWidth;
  const boxH = img.offsetHeight;
  const nw = img.naturalWidth;
  const nh = img.naturalHeight;
  if (!nw || !nh || !boxW || !boxH) return { width: boxW, height: boxH };
  const scale = Math.min(boxW / nw, boxH / nh);
  return { width: nw * scale, height: nh * scale };
}

/** Whether a point (at 1x zoom) falls on the photo rather than the bars beside it. */
function isOverFittedImage(img: HTMLImageElement, clientX: number, clientY: number): boolean {
  const rect = img.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return true;
  const shown = fittedImageSize(img);
  if (!shown.width || !shown.height) return true;
  const cx = rect.left + rect.width / 2;
  const cy = rect.top + rect.height / 2;
  return (
    Math.abs(clientX - cx) <= shown.width / 2 + 1 && Math.abs(clientY - cy) <= shown.height / 2 + 1
  );
}

// Browsers can reuse a failed request. Give each explicit retry its own
// request URL but keep the canonical URL as the preview and cache identity.
function useMediaRetry(url: string | null, failure: string | null) {
  const [retry, setRetry] = useState<{ url: string; count: number; ready: boolean } | null>(null);
  const active = retry?.url === url ? retry : null;
  const waiting = Boolean(active && !active.ready && failure === url);
  useEffect(() => {
    if (retry && !active) {
      setRetry(null);
      return;
    }
    if (!active || !waiting) return;
    // Match the server's cooldown after a failed manual attempt.
    const timer = window.setTimeout(() => setRetry({ ...active, ready: true }), 3000);
    return () => window.clearTimeout(timer);
  }, [active, retry, waiting]);
  return {
    src: active ? `${active.url}${active.url.includes('?') ? '&' : '?'}retry=${active.count}` : url,
    attempt: active?.count ?? 0,
    waiting,
    request: () => {
      if (url && !waiting) setRetry({ url, count: (active?.count ?? 0) + 1, ready: false });
    },
  };
}

export { clearLightboxCaches };

interface ExitingSlide {
  key: string;
  assetId: string;
  previewUrl: string;
  thumbUrl: string;
  dir: 'next' | 'prev';
}

export const Lightbox: React.FC = () => {
  const lightboxAssetId = useAppStore((s) => s.lightboxAssetId);
  const lightboxAssetIds = useAppStore((s) => s.lightboxAssetIds);
  const lightboxInitialTimestampSec = useAppStore((s) => s.lightboxInitialTimestampSec);
  const closeLightbox = useAppStore((s) => s.closeLightbox);
  const setLightboxAsset = useAppStore((s) => s.setLightboxAsset);
  const removeLightboxAsset = useAppStore((s) => s.removeLightboxAsset);
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const user = useAppStore((s) => s.user);
  const authenticated = useAppStore((s) => s.authenticated);

  const canMutate = user?.role === 'admin' || user?.role === 'contributor';

  // Active version inside a multi-version stack (null = use the timeline slot's `lightboxAssetId`).
  const [activeVersionId, setActiveVersionId] = useState<string | null>(null);
  const displayedAssetId = lightboxAssetId ? (activeVersionId ?? lightboxAssetId) : null;
  const displayedRef = useRef(displayedAssetId);
  displayedRef.current = displayedAssetId;

  useEffect(() => {
    setActiveVersionId(null);
  }, [lightboxAssetId]);

  const [detail, setDetail] = useState<AssetDetail | null>(() =>
    displayedAssetId ? getCachedDetail(displayedAssetId) : null,
  );
  const [detailLoading, setDetailLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [infoOpen, setInfoOpen] = useState(false);
  const [infoRendered, setInfoRendered] = useState(false);
  const [isMobileViewport, setIsMobileViewport] = useState<boolean>(readIsMobileViewport);
  const [sheetDragY, setSheetDragY] = useState(0);
  const [sheetDragging, setSheetDragging] = useState(false);
  const [sharing, setSharing] = useState(false);
  const [trashing, setTrashing] = useState(false);

  const [rawDemosaic, setRawDemosaic] = useState(false);
  const [livePlaying, setLivePlaying] = useState(false);
  const [liveVideoReady, setLiveVideoReady] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState(ZERO_PAN);
  const [mediaStateAssetId, setMediaStateAssetId] = useState<string | null>(displayedAssetId);
  const [isDragging, setIsDragging] = useState(false);
  const [animateZoom, setAnimateZoom] = useState(false);

  // Stacked zero-flash media readiness state
  const [previewLoadedUrl, setPreviewLoadedUrl] = useState<string | null>(null);
  const [underlayDismissedUrl, setUnderlayDismissedUrl] = useState<string | null>(null);
  const [readyOverlayUrl, setReadyOverlayUrl] = useState<string | null>(null);
  const [readyOverlayAssetId, setReadyOverlayAssetId] = useState<string | null>(null);
  const [decodedOverlay, setDecodedOverlay] = useState<{
    url: string;
    width: number;
    height: number;
  } | null>(null);
  const [viewerHidden, setViewerHidden] = useState(pageHidden);
  const [detailAttempt, setDetailAttempt] = useState(0);
  const [previewFailure, setPreviewFailure] = useState<string | null>(null);
  const [overlayFailure, setOverlayFailure] = useState<string | null>(null);
  const retryDetails = useCallback(() => setDetailAttempt((n) => n + 1), []);

  // Smooth dual-slot slide transition state
  const [navDir, setNavDir] = useState<'fade' | 'next' | 'prev'>('fade');
  const [exitingSlide, setExitingSlide] = useState<ExitingSlide | null>(null);

  const overlayRef = useRef<HTMLDivElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const visibleOverlayRef = useRef<HTMLImageElement | null>(null);
  const visiblePhoto = useCallback(() => visibleOverlayRef.current ?? imgRef.current, []);
  const infoDrawerRef = useRef<HTMLElement | null>(null);
  const shareAbortRef = useRef<AbortController | null>(null);
  const activeAssetIdRef = useRef<string | null>(displayedAssetId);
  activeAssetIdRef.current = displayedAssetId;
  const exitingTimerRef = useRef<number | null>(null);
  const slideSeqRef = useRef(0);
  const prevAssetRef = useRef<{ id: string; previewUrl: string } | null>(null);
  const zoomRef = useRef(1);
  const panRef = useRef(ZERO_PAN);
  const readyOverlayUrlRef = useRef<string | null>(null);
  const infoOpenRef = useRef(false);
  const closeLightboxRef = useRef(closeLightbox);
  const lastTouchAtRef = useRef(0);
  const touchLongPressLiveRef = useRef(false);
  const sheetDragStartYRef = useRef<number | null>(null);
  const sheetDragAtRef = useRef(0);
  zoomRef.current = zoom;
  panRef.current = pan;
  readyOverlayUrlRef.current = readyOverlayUrl;
  infoOpenRef.current = infoOpen;
  closeLightboxRef.current = closeLightbox;

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 767px)');
    const onChange = () => setIsMobileViewport(mq.matches);
    onChange();
    if (typeof mq.addEventListener === 'function') {
      mq.addEventListener('change', onChange);
      return () => mq.removeEventListener('change', onChange);
    }
    mq.addListener(onChange);
    return () => mq.removeListener(onChange);
  }, []);

  // Stop a playing Live Photo clip when the window is closed to the tray or the tab is hidden.
  useEffect(() => {
    const onVisibilityChange = () => {
      const hidden = pageHidden();
      setViewerHidden(hidden);
      if (!hidden) return;
      setLivePlaying(false);
      setLiveVideoReady(false);
    };
    return observeVisibility(onVisibilityChange);
  }, []);

  useEffect(() => {
    if (infoOpen) {
      setInfoRendered(true);
      setSheetDragY(0);
      setSheetDragging(false);
      return;
    }
    const t = window.setTimeout(() => {
      setInfoRendered(false);
      setSheetDragY(0);
      setSheetDragging(false);
    }, INFO_SHEET_EXIT_MS);
    return () => window.clearTimeout(t);
  }, [infoOpen]);

  useEffect(() => {
    const el = infoDrawerRef.current as (HTMLElement & { inert?: boolean }) | null;
    if (el) {
      el.inert = !infoOpen;
    }
  }, [infoOpen]);

  // Listen for mobile browser Back button while Info sheet is open so Back closes Info first
  // (matching Escape behavior) before closing Lightbox.
  useEffect(() => {
    if (typeof window === 'undefined') return;
    const onPop = (e: Event) => {
      if (infoOpenRef.current) {
        e.preventDefault();
        setInfoOpen(false);
      }
    };
    window.addEventListener('tp:lightbox-popstate', onPop);
    return () => window.removeEventListener('tp:lightbox-popstate', onPop);
  }, []);

  // Touch & pointer gesture tracking
  const gestureRef = useRef<{
    startX: number;
    startY: number;
    startPanX: number;
    startPanY: number;
    pinchStartDist: number | null;
    pinchStartZoom: number;
    wasPinching: boolean;
    lastTapAt: number;
    lastTapX: number;
    lastTapY: number;
    ignoreTouch: boolean;
    longPressTimer: number | null;
    dragging: boolean;
    didDrag: boolean;
  }>({
    startX: 0,
    startY: 0,
    startPanX: 0,
    startPanY: 0,
    pinchStartDist: null,
    pinchStartZoom: 1,
    wasPinching: false,
    lastTapAt: 0,
    lastTapX: 0,
    lastTapY: 0,
    ignoreTouch: false,
    longPressTimer: null,
    dragging: false,
    didDrag: false,
  });

  // Clear caches when user signs out so another profile never sees stale details.
  useEffect(() => {
    if (!authenticated) {
      clearLightboxCaches();
    }
  }, [authenticated]);

  const clearLongPress = useCallback(() => {
    if (gestureRef.current.longPressTimer !== null) {
      window.clearTimeout(gestureRef.current.longPressTimer);
      gestureRef.current.longPressTimer = null;
    }
  }, []);

  useEffect(() => {
    return () => {
      clearLongPress();
      if (exitingTimerRef.current !== null) {
        window.clearTimeout(exitingTimerRef.current);
        exitingTimerRef.current = null;
      }
    };
  }, [clearLongPress]);

  const currentIndex = useMemo(() => {
    if (!lightboxAssetId) return -1;
    return lightboxAssetIds.indexOf(lightboxAssetId);
  }, [lightboxAssetId, lightboxAssetIds]);

  const hasPrev = currentIndex > 0;
  const hasNext = currentIndex >= 0 && currentIndex < lightboxAssetIds.length - 1;

  const navigateWithSlide = useCallback(
    (targetId: string, dir: 'next' | 'prev') => {
      if (lightboxAssetId && lightboxAssetId !== targetId) {
        const curPreview =
          prevAssetRef.current?.id === lightboxAssetId
            ? prevAssetRef.current.previewUrl
            : previewUrlFor(null, lightboxAssetId);
        slideSeqRef.current += 1;
        setExitingSlide({
          key: `${lightboxAssetId}-${slideSeqRef.current}`,
          assetId: lightboxAssetId,
          previewUrl: curPreview,
          thumbUrl: viewerThumbUrl(lightboxAssetId),
          dir,
        });
        if (exitingTimerRef.current !== null) {
          window.clearTimeout(exitingTimerRef.current);
        }
        exitingTimerRef.current = window.setTimeout(() => {
          setExitingSlide(null);
          exitingTimerRef.current = null;
        }, SLIDE_TRANSITION_MS + 30);
      }
      // Reset zoom/pan/overlay immediately on navigation so the next slide never renders a 1-frame flash
      // of the previous photo's zoom/pan or hi-res layer before effects run.
      setAnimateZoom(false);
      setZoom(1);
      setPan(ZERO_PAN);
      setRawDemosaic(false);
      setLivePlaying(false);
      setLiveVideoReady(false);
      setReadyOverlayUrl(null);
      setReadyOverlayAssetId(null);
      setDecodedOverlay(null);
      setMediaStateAssetId(targetId);
      setNavDir(dir);
      setLightboxAsset(targetId);
    },
    [lightboxAssetId, setLightboxAsset],
  );

  const goPrev = useCallback(() => {
    if (!hasPrev) return;
    navigateWithSlide(lightboxAssetIds[currentIndex - 1], 'prev');
  }, [currentIndex, hasPrev, lightboxAssetIds, navigateWithSlide]);

  const goNext = useCallback(() => {
    if (!hasNext) return;
    navigateWithSlide(lightboxAssetIds[currentIndex + 1], 'next');
  }, [currentIndex, hasNext, lightboxAssetIds, navigateWithSlide]);

  useEffect(() => {
    clearLongPress();
    shareAbortRef.current?.abort();
    shareAbortRef.current = null;
    setSharing(false);
    gestureRef.current.lastTapAt = 0;
    gestureRef.current.ignoreTouch = false;
    if (!displayedAssetId) {
      releasePreviewImages();
      setDetail(null);
      setDetailLoading(false);
      setInfoOpen(false);
      setInfoRendered(false);
      setMediaStateAssetId(null);
      setReadyOverlayUrl(null);
      setReadyOverlayAssetId(null);
      setDecodedOverlay(null);
      setNavDir('fade');
      setExitingSlide(null);
      prevAssetRef.current = null;
      if (exitingTimerRef.current !== null) {
        window.clearTimeout(exitingTimerRef.current);
        exitingTimerRef.current = null;
      }
      return;
    }

    // Merge changes made while details were loading without replacing newer metadata.
    let favorite = pendingFavorite(displayedAssetId);
    const withStar = (item: AssetDetail): AssetDetail =>
      favorite === undefined || favorite === item.summary.is_favorite
        ? item
        : { ...item, summary: { ...item.summary, is_favorite: favorite } };
    const showFavorite = (next: boolean) => {
      favorite = next;
      const stored = getCachedDetail(displayedAssetId);
      if (stored) setCachedDetail(displayedAssetId, withStar(stored));
      setDetail((previous) =>
        previous?.summary.id === displayedAssetId && previous.summary.is_favorite !== next
          ? { ...previous, summary: { ...previous.summary, is_favorite: next } }
          : previous,
      );
    };
    const stop = subscribeAssetPatches((id, patch) => {
      if (id === displayedAssetId && patch.is_favorite !== undefined)
        showFavorite(patch.is_favorite);
    });
    const stopBatches = subscribeFavoriteBatches((ids, next) => {
      if (ids.includes(displayedAssetId)) showFavorite(next);
    });
    const cached = getCachedDetail(displayedAssetId);
    const nextPreview = previewUrlFor(cached?.playback.preview_url, displayedAssetId);
    prevAssetRef.current = { id: displayedAssetId, previewUrl: nextPreview };

    let active = true;
    setError(null);
    setPreviewFailure(null);
    setOverlayFailure(null);
    setMediaStateAssetId(displayedAssetId);
    setRawDemosaic(false);
    setLivePlaying(false);
    setLiveVideoReady(false);
    setAnimateZoom(false);
    setZoom(1);
    setPan(ZERO_PAN);
    setReadyOverlayUrl(null);
    setReadyOverlayAssetId(null);
    setDecodedOverlay(null);
    const alreadyDecoded = decodedUrlSet.has(nextPreview);
    setPreviewLoadedUrl(alreadyDecoded ? nextPreview : null);
    setUnderlayDismissedUrl(alreadyDecoded ? nextPreview : null);

    if (cached) {
      setDetail(withStar(cached));
      setDetailLoading(false);
    } else {
      setDetailLoading(true);
    }

    const controller = new AbortController();
    let checking = false;
    let pending = true;
    let currentUrl = cached?.playback.preview_url;
    let initial = true;
    // A long read may span several watcher batches. Keep one follow-up
    // and defer it until the window returns instead of polling in the tray.
    const checkFile = async () => {
      if (!active || checking || !pending || pageHidden()) return;
      checking = true;
      pending = false;
      try {
        const res = await getAssetDetail(displayedAssetId, controller.signal);
        if (!active) return;
        const updated = withStar(res);
        const url = updated.playback.preview_url;
        // An unrelated import should not disturb zoom, playback or the inspector.
        if (!initial && currentUrl === url) return;
        if (currentUrl && currentUrl !== url) {
          releasePreview(previewUrlFor(currentUrl, displayedAssetId));
          shareAbortRef.current?.abort();
          setLivePlaying(false);
          setLiveVideoReady(false);
          setPreviewFailure(null);
          setOverlayFailure(null);
        }
        initial = false;
        currentUrl = url;
        setError(null);
        setCachedDetail(displayedAssetId, updated);
        setDetail(updated);
        prevAssetRef.current = {
          id: displayedAssetId,
          previewUrl: previewUrlFor(url, displayedAssetId),
        };
      } catch (err) {
        if (!active) return;
        const revoked = err instanceof ApiClientError && [401, 403, 404].includes(err.status);
        if (revoked) {
          currentUrl = undefined;
          clearLightboxCaches();
          setDetail(null);
        }
        if (!currentUrl) setError(errorMessage(err));
      } finally {
        checking = false;
        if (active) {
          setDetailLoading(false);
          if (pending) void checkFile();
        }
      }
    };
    const stopUpdates = useAppStore.subscribe((state, previous) => {
      if (state.authenticated && state.mediaRefresh !== previous.mediaRefresh) {
        pending = true;
        void checkFile();
      }
    });
    const stopVisibility = observeVisibility(() => void checkFile());
    void checkFile();
    return () => {
      active = false;
      stop();
      stopBatches();
      stopUpdates();
      stopVisibility();
      controller.abort();
      clearLongPress();
    };
  }, [clearLongPress, displayedAssetId, detailAttempt]);

  // Preload neighbouring previews AND AssetDetail metadata so photo switching is instant &
  // fast while keeping only the closest neighbors in memory.
  useEffect(() => {
    if (viewerHidden || !lightboxAssetId || currentIndex < 0) return;
    let cancelled = false;
    const ahead = navDir === 'prev' ? -1 : 1;
    const controller = new AbortController();
    const offsets = [ahead, -ahead, 2 * ahead];
    const neighbors = offsets
      .map((delta) => lightboxAssetIds[currentIndex + delta])
      .filter((id): id is string => Boolean(id) && id !== lightboxAssetId);

    // Wait until stepping pauses: holding an arrow key would otherwise start a burst of
    // requests for photos that are skipped past before they arrive.
    const timer = window.setTimeout(() => {
      for (const id of neighbors) {
        const cached = getCachedDetail(id);
        preloadPreviewUrl(previewUrlFor(cached?.playback.preview_url, id));
        if (!cached) {
          void getAssetDetail(id, controller.signal)
            .then((res) => {
              if (cancelled) return;
              setCachedDetail(id, res);
              if (res.playback.preview_url) {
                preloadPreviewUrl(sizedPreviewUrl(res.playback.preview_url));
              }
            })
            .catch(() => {});
        }
      }
    }, 120);

    return () => {
      cancelled = true;
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [currentIndex, lightboxAssetId, lightboxAssetIds, navDir, viewerHidden]);

  const activeDetail = detail?.summary.id === displayedAssetId ? detail : null;
  // Keep prior detail ONLY to stabilize non-conflicting toolbar layout during cold cache misses.
  const toolbarDetail =
    activeDetail ??
    (detail?.stack_members?.some((member) => member.asset_id === displayedAssetId) ? detail : null);
  const stackMembers = useMemo(
    () => activeDetail?.stack_members ?? toolbarDetail?.stack_members ?? [],
    [activeDetail?.stack_members, toolbarDetail?.stack_members],
  );
  const currentStackGroupId = activeDetail?.summary.stack_group_id ?? null;

  // Preload sibling versions in the active stack so switching Edited <-> JPEG <-> RAW is instant.
  useEffect(() => {
    if (viewerHidden || !displayedAssetId || stackMembers.length <= 1) return;
    let cancelled = false;
    const controller = new AbortController();
    for (const member of stackMembers.filter((m) => m.asset_id !== displayedAssetId).slice(0, 2)) {
      if (member.asset_id === displayedAssetId) continue;
      const cached = getCachedDetail(member.asset_id);
      preloadPreviewUrl(previewUrlFor(cached?.playback.preview_url, member.asset_id));
      if (!cached) {
        void getAssetDetail(member.asset_id, controller.signal)
          .then((res) => {
            if (cancelled) return;
            setCachedDetail(member.asset_id, res);
            if (res.playback.preview_url) {
              preloadPreviewUrl(sizedPreviewUrl(res.playback.preview_url));
            }
          })
          .catch(() => {});
      }
    }
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [displayedAssetId, stackMembers, viewerHidden]);

  const switchStackVersion = useCallback(
    (targetAssetId: string) => {
      if (!lightboxAssetId || targetAssetId === displayedAssetId) return;
      // Instant Before/After swap in place (no directional slide animation).
      setNavDir('fade');
      setExitingSlide(null);
      if (exitingTimerRef.current !== null) {
        window.clearTimeout(exitingTimerRef.current);
        exitingTimerRef.current = null;
      }
      setActiveVersionId(targetAssetId === lightboxAssetId ? null : targetAssetId);
    },
    [displayedAssetId, lightboxAssetId],
  );

  const handleInspectorAssetUpdated = useCallback((updated: AssetDetail) => {
    setCachedDetail(updated.summary.id, updated);
    setDetail((current) => (current?.summary.id === updated.summary.id ? updated : current));
  }, []);

  const toggleBeforeAfterVersion = useCallback(() => {
    if (stackMembers.length <= 1 || !displayedAssetId) return;
    const coverMember = stackMembers.find((m) => m.is_cover) ?? stackMembers[0];
    const compareMember =
      stackMembers.find(
        (m) => (m.stack_role === 'raw' || m.is_raw) && m.asset_id !== coverMember.asset_id,
      ) ?? stackMembers.find((m) => m.asset_id !== coverMember.asset_id);
    if (!compareMember) return;
    const nextId =
      displayedAssetId === coverMember.asset_id ? compareMember.asset_id : coverMember.asset_id;
    switchStackVersion(nextId);
  }, [displayedAssetId, stackMembers, switchStackVersion]);

  const cycleStackVersion = useCallback(() => {
    if (stackMembers.length <= 1 || !displayedAssetId) return;
    const idx = stackMembers.findIndex((m) => m.asset_id === displayedAssetId);
    const next = stackMembers[(idx + 1) % stackMembers.length];
    if (next) switchStackVersion(next.asset_id);
  }, [displayedAssetId, stackMembers, switchStackVersion]);

  const handleSetAsStackCover = useCallback(async () => {
    if (!canMutate || !currentStackGroupId || !displayedAssetId) return;
    try {
      await setStackCover(currentStackGroupId, displayedAssetId);
      for (const m of stackMembers) {
        detailCache.delete(m.asset_id);
      }
      const refreshed = await getAssetDetail(displayedAssetId);
      setCachedDetail(displayedAssetId, refreshed);
      setDetail((prev) => (prev?.summary.id === displayedAssetId ? refreshed : prev));
      bumpLibraryRevision();
      notifySuccess('Updated stack cover');
    } catch (err) {
      notifyError(err, 'Could not set stack cover');
    }
  }, [bumpLibraryRevision, canMutate, currentStackGroupId, displayedAssetId, stackMembers]);

  const handleRemoveFromStack = useCallback(async () => {
    if (!canMutate || !currentStackGroupId || !displayedAssetId) return;
    try {
      await removeFromStack(currentStackGroupId, displayedAssetId);
      for (const m of stackMembers) {
        detailCache.delete(m.asset_id);
      }
      const refreshed = await getAssetDetail(displayedAssetId);
      setCachedDetail(displayedAssetId, refreshed);
      setDetail((prev) => (prev?.summary.id === displayedAssetId ? refreshed : prev));
      bumpLibraryRevision();
      notifySuccess('Removed photo from stack');
    } catch (err) {
      notifyError(err, 'Could not remove from stack');
    }
  }, [bumpLibraryRevision, canMutate, currentStackGroupId, displayedAssetId, stackMembers]);

  const clampPan = useCallback(
    (x: number, y: number, targetZoom: number) => {
      if (targetZoom <= 1.02) return { x: 0, y: 0 };
      const stage = stageRef.current;
      const img = visiblePhoto();
      if (!stage || !img) return { x, y };
      const shown = fittedImageSize(img);
      const maxX = Math.max(0, (shown.width * targetZoom - stage.clientWidth) / 2 + 48);
      const maxY = Math.max(0, (shown.height * targetZoom - stage.clientHeight) / 2 + 48);
      return {
        x: Math.max(-maxX, Math.min(maxX, x)),
        y: Math.max(-maxY, Math.min(maxY, y)),
      };
    },
    [visiblePhoto],
  );

  const handleToggleFavorite = useCallback(() => {
    if (canMutate && displayedAssetId && activeDetail)
      void togglePhotoFavorite(displayedAssetId, activeDetail.summary.is_favorite);
  }, [activeDetail, canMutate, displayedAssetId]);

  const handleMoveToTrash = useCallback(async () => {
    // Wait for this photo's own details: the previous photo's stack must never decide what
    // is shown next.
    if (!canMutate || !displayedAssetId || trashing || !activeDetail) return;
    const generation = profileGeneration();
    const trashedId = displayedAssetId;
    const ownStack = activeDetail.stack_members ?? [];
    setTrashing(true);
    try {
      const res = await trashAssets([trashedId]);
      if (generation !== profileGeneration()) return;
      notifyTrashed(res, 'Moved item to Trash');
      if (!res.trashed_count) {
        bumpLibraryRevision();
        return;
      }
      detailCache.delete(trashedId);
      for (const m of ownStack) {
        detailCache.delete(m.asset_id);
      }
      // If user trashed one version of a multi-version stack, switch to another surviving version.
      const remainingSibling = ownStack.find((m) => m.asset_id !== trashedId);
      // Take the photo out of the grid it was opened from in place: reloading the whole library
      // for one photo is slow. Stacks (the tile changes), search results and other lists reload.
      const handled = !remainingSibling && publishAssetsTrashed([trashedId]);
      if (!handled || useAppStore.getState().searchActive) {
        bumpLibraryRevision();
      }
      if (remainingSibling) {
        if (
          displayedRef.current === trashedId &&
          useAppStore.getState().lightboxAssetId === lightboxAssetId
        )
          switchStackVersion(remainingSibling.asset_id);
      } else if (lightboxAssetId) {
        removeLightboxAsset(lightboxAssetId);
      }
    } catch (err) {
      if (generation === profileGeneration()) notifyError(err, 'Could not move item to Trash');
    } finally {
      setTrashing(false);
    }
  }, [
    activeDetail,
    bumpLibraryRevision,
    canMutate,
    displayedAssetId,
    lightboxAssetId,
    removeLightboxAsset,
    switchStackVersion,
    trashing,
  ]);

  const togglePixelPeepZoom = useCallback(() => {
    setAnimateZoom(true);
    setZoom((prev) => {
      if (prev > 1.02) {
        setPan({ x: 0, y: 0 });
        return 1;
      }
      return 2.5;
    });
  }, []);

  // Dedicated Escape layer effect keyed ONLY on open/closed state so detail fetches or Info drawer
  // toggles never re-register the Lightbox layer above open ContextMenus or confirm dialogs.
  const isLightboxOpen = Boolean(lightboxAssetId);
  useEffect(() => {
    if (!isLightboxOpen) return;
    const restoreFocus = focusDialog(overlayRef.current);
    const layer = pushEscapeLayer();
    const onEscape = (event: KeyboardEvent) => {
      if (isTopEscapeLayer(layer)) cycleDialogTab(event, overlayRef.current);
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        if (infoOpenRef.current) {
          setInfoOpen(false);
        } else {
          closeLightboxRef.current();
        }
      }
    };
    document.addEventListener('keydown', onEscape);
    return () => {
      document.removeEventListener('keydown', onEscape);
      popEscapeLayer(layer);
      restoreFocus();
    };
  }, [isLightboxOpen]);

  // Lightbox keyboard shortcuts
  useEffect(() => {
    if (!lightboxAssetId) return;

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        return;
      }

      if (event.metaKey || event.ctrlKey || event.altKey) {
        return;
      }

      if (event.target instanceof Element && event.target.closest('[role="menu"]')) return;
      // Never steal shortcuts while a context menu or confirmation modal is open above Lightbox
      if (useContextMenuStore.getState().open || useFeedback.getState().confirm) {
        return;
      }

      const target = event.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === 'INPUT' ||
          target.tagName === 'TEXTAREA' ||
          target.tagName === 'SELECT' ||
          target.isContentEditable)
      ) {
        return;
      }

      switch (event.key) {
        case 'ArrowLeft':
          event.preventDefault();
          goPrev();
          break;
        case 'ArrowRight':
          event.preventDefault();
          goNext();
          break;
        case 'Home':
          if (lightboxAssetIds.length > 0 && currentIndex !== 0) {
            event.preventDefault();
            navigateWithSlide(lightboxAssetIds[0], 'prev');
          }
          break;
        case 'End':
          if (lightboxAssetIds.length > 0 && currentIndex !== lightboxAssetIds.length - 1) {
            event.preventDefault();
            navigateWithSlide(lightboxAssetIds[lightboxAssetIds.length - 1], 'next');
          }
          break;
        case 'f':
        case 'F':
          event.preventDefault();
          void handleToggleFavorite();
          break;
        case 'i':
        case 'I':
          event.preventDefault();
          setInfoOpen((prev) => !prev);
          break;
        case '\\':
          if (stackMembers.length > 1) {
            event.preventDefault();
            toggleBeforeAfterVersion();
          }
          break;
        case 'v':
        case 'V':
          if (stackMembers.length > 1) {
            event.preventDefault();
            cycleStackVersion();
          }
          break;
        case '+':
        case '=':
          event.preventDefault();
          setAnimateZoom(true);
          setZoom((prev) => Math.min(5, Number((prev + 0.5).toFixed(2))));
          break;
        case '-':
          event.preventDefault();
          setAnimateZoom(true);
          setZoom((prev) => {
            const next = Math.max(1, Number((prev - 0.5).toFixed(2)));
            if (next <= 1.02) {
              setPan(ZERO_PAN);
              return 1;
            }
            setPan((p) => clampPan(p.x, p.y, next));
            return next;
          });
          break;
        case '0':
          event.preventDefault();
          setAnimateZoom(true);
          setZoom(1);
          setPan(ZERO_PAN);
          break;
        case ' ': {
          // Let focused buttons, links, and native <video controls> handle Space natively without double-toggling
          if (
            target &&
            (target.tagName === 'BUTTON' || target.tagName === 'A' || target.tagName === 'VIDEO')
          ) {
            break;
          }
          const isLivePhoto = Boolean(
            activeDetail?.playback.live_video_url ||
            activeDetail?.summary.kind === 'live_photo' ||
            activeDetail?.summary.kind === 'motion_photo',
          );
          if (isLivePhoto) {
            event.preventDefault();
            setLivePlaying((prev) => {
              if (prev) setLiveVideoReady(false);
              return !prev;
            });
            break;
          }
          const start = stageRef.current?.querySelector<HTMLButtonElement>('[data-video-start]');
          if (start) {
            event.preventDefault();
            if (!event.repeat) start.click();
            break;
          }
          const videoEl = stageRef.current?.querySelector('video');
          if (videoEl) {
            event.preventDefault();
            if (videoEl.paused) void videoEl.play().catch(() => {});
            else videoEl.pause();
          }
          break;
        }
      }
    };

    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [
    activeDetail,
    clampPan,
    currentIndex,
    cycleStackVersion,
    goNext,
    goPrev,
    handleToggleFavorite,
    lightboxAssetId,
    lightboxAssetIds,
    navigateWithSlide,
    stackMembers.length,
    toggleBeforeAfterVersion,
  ]);

  const isVideo =
    activeDetail?.summary.kind === 'video' ||
    activeDetail?.playback.mode === 'direct' ||
    activeDetail?.playback.mode === 'hls';

  const hasRaw = Boolean(
    activeDetail?.playback.has_raw ||
    activeDetail?.summary.kind === 'raw_jpg_stack' ||
    activeDetail?.files.some((f) => f.file_role === 'raw'),
  );

  const hasLiveClip = Boolean(
    activeDetail?.playback.live_video_url ||
    activeDetail?.summary.kind === 'live_photo' ||
    activeDetail?.summary.kind === 'motion_photo',
  );

  const primaryFile =
    activeDetail?.files.find((f) => f.file_role === 'primary') ?? activeDetail?.files[0];
  const primaryExt = primaryFile?.rel_path.split('.').pop()?.toLowerCase() ?? '';
  // Preview and zoom should show the same version. For a pair, the
  // original URL by itself points at the RAW even while Preview is selected.
  const companion = activeDetail?.files.find(
    (f) => f.file_role === 'jpeg_companion' && !f.is_missing,
  );
  const fullResUrl = useMemo(() => {
    if (!activeDetail || !displayedAssetId || isVideo) return null;
    const previewFile = rawDemosaic ? undefined : companion;
    const ext = previewFile?.extension.toLowerCase() || primaryExt;
    const native = ['jpg', 'jpeg', 'png', 'webp', 'avif', 'gif', 'bmp'].includes(ext);
    return mediaOriginalUrl(displayedAssetId, {
      original: activeDetail.playback.original_url,
      fileRole: previewFile?.file_role,
      mode: rawDemosaic || (ext !== '' && !native) ? 'raw_demosaic' : undefined,
    });
  }, [activeDetail, companion, displayedAssetId, isVideo, primaryExt, rawDemosaic]);

  // Zero-flash stacked hi-res / RAW overlay:
  // Keeps the base preview <img> untouched underneath; mounts the overlay <img> at opacity 0
  // and fades it in after decode. A brief grace period after zooming out
  // avoids another download if the user immediately zooms back in.
  const wantsOverlay = Boolean(
    !viewerHidden && displayedAssetId && !isVideo && fullResUrl && (rawDemosaic || zoom > 1.02),
  );

  const activeOverlayUrl =
    readyOverlayAssetId === displayedAssetId && readyOverlayUrl === fullResUrl
      ? readyOverlayUrl
      : null;
  // Keep only this element's decoded size. A URL in the navigation cache
  // does not guarantee that a newly mounted <img> can be shown yet.
  const overlay = decodedOverlay?.url === activeOverlayUrl ? decodedOverlay : null;
  const hiResLoading = Boolean(wantsOverlay && !overlay && overlayFailure !== fullResUrl);

  useEffect(() => {
    if (activeOverlayUrl) return;
    setDecodedOverlay(null);
    if (wantsOverlay) {
      setReadyOverlayUrl(fullResUrl);
      setReadyOverlayAssetId(displayedAssetId);
    } else {
      setReadyOverlayUrl(null);
      setReadyOverlayAssetId(null);
    }
  }, [activeOverlayUrl, displayedAssetId, fullResUrl, wantsOverlay]);

  // Dismiss thumbnail underlay after preview fade completes, even if onTransitionEnd doesn't fire
  // (e.g., prefers-reduced-motion or synchronous HTTP cache hits).
  const activePreviewUrl = displayedAssetId
    ? previewUrlFor(activeDetail?.playback.preview_url, displayedAssetId)
    : null;
  const previewRetry = useMediaRetry(activePreviewUrl, previewFailure);
  const overlayRetry = useMediaRetry(activeOverlayUrl, overlayFailure);
  const activePreviewReady = Boolean(
    activePreviewUrl &&
    (previewLoadedUrl === activePreviewUrl || decodedUrlSet.has(activePreviewUrl)),
  );
  // The JPEG and the RAW may have different crops or orientations.
  // Return to Preview immediately even if we retain the RAW for reuse.
  const showOverlay = Boolean(overlay && (wantsOverlay || !activePreviewReady || !hasRaw));
  useEffect(() => {
    if (zoomRef.current <= 1.02) return;
    setPan((p) => {
      const next = clampPan(p.x, p.y, zoomRef.current);
      return next.x === p.x && next.y === p.y ? p : next;
    });
  }, [clampPan, showOverlay]);

  useEffect(() => {
    if (!activePreviewUrl || !activePreviewReady || underlayDismissedUrl === activePreviewUrl) {
      return;
    }
    const t = window.setTimeout(() => {
      setUnderlayDismissedUrl(activePreviewUrl);
    }, 220);
    return () => window.clearTimeout(t);
  }, [activePreviewReady, activePreviewUrl, underlayDismissedUrl]);

  // Keep the last good frame if the original is the only usable image.
  // Once the preview is ready at 1x, release the much larger decoded
  // original after a short grace period. Hiding the window drops it now.
  useEffect(() => {
    if (!readyOverlayUrl || (!viewerHidden && (wantsOverlay || !activePreviewReady))) return;
    const release = () => {
      setReadyOverlayUrl(null);
      setReadyOverlayAssetId(null);
      setDecodedOverlay(null);
      setOverlayFailure(null);
    };
    if (viewerHidden) {
      release();
      return;
    }
    const timer = window.setTimeout(release, 8000);
    return () => window.clearTimeout(timer);
  }, [activePreviewReady, readyOverlayUrl, viewerHidden, wantsOverlay]);

  useEffect(() => {
    if (!activePreviewUrl || activePreviewReady || error || isVideo || viewerHidden) return;
    const timer = window.setTimeout(() => setPreviewFailure(activePreviewUrl), 25_000);
    return () => window.clearTimeout(timer);
  }, [activePreviewReady, activePreviewUrl, error, isVideo, viewerHidden, previewRetry.attempt]);

  useEffect(() => {
    if (!activeOverlayUrl || !hiResLoading) return;
    const timer = window.setTimeout(() => {
      setOverlayFailure(activeOverlayUrl);
    }, 45_000);
    return () => window.clearTimeout(timer);
  }, [activeOverlayUrl, hiResLoading, overlayRetry.attempt]);

  // Native non-passive wheel zoom listener with pointer focal-point anchoring & zero CSS transition jitter.
  useEffect(() => {
    const el = stageRef.current;
    if (!el || !lightboxAssetId) return;
    const onNativeWheel = (e: WheelEvent) => {
      if (isVideo) return;
      if (Math.abs(e.deltaY) < 1) return;
      e.preventDefault();
      setAnimateZoom(false);

      const curZoom = zoomRef.current;
      const curPan = panRef.current;
      // Smooth continuous delta scaling for both trackpad pinch/scroll and notched mice.
      const clampedDelta = Math.max(-140, Math.min(140, e.deltaY));
      const factor = Math.exp(-clampedDelta * 0.0025);
      const nextZoom = Math.min(5, Math.max(1, Number((curZoom * factor).toFixed(3))));
      if (nextZoom <= 1.02) {
        setZoom(1);
        setPan({ x: 0, y: 0 });
        return;
      }

      const rect = el.getBoundingClientRect();
      const cx = rect.left + rect.width / 2;
      const cy = rect.top + rect.height / 2;
      const dx = e.clientX - cx;
      const dy = e.clientY - cy;
      const ratio = nextZoom / curZoom;
      const nextPanX = curPan.x * ratio + dx * (1 - ratio);
      const nextPanY = curPan.y * ratio + dy * (1 - ratio);
      setZoom(nextZoom);
      setPan(clampPan(nextPanX, nextPanY, nextZoom));
    };
    el.addEventListener('wheel', onNativeWheel, { passive: false });
    return () => {
      el.removeEventListener('wheel', onNativeWheel);
    };
  }, [clampPan, isVideo, lightboxAssetId]);

  // Re-clamp pan if desktop info drawer toggles open/closed while zoomed
  useEffect(() => {
    if (!lightboxAssetId || isMobileViewport || zoomRef.current <= 1.02) return;
    const t = window.setTimeout(() => {
      setPan((p) => clampPan(p.x, p.y, zoomRef.current));
    }, INFO_SHEET_EXIT_MS + 20);
    return () => window.clearTimeout(t);
  }, [clampPan, infoOpen, isMobileViewport, lightboxAssetId]);

  // Promote the zoom surface to its own GPU layer only while it is moving. A layer that keeps
  // `will-change: transform` is rasterized once at 1x and then stretched, so zooming in would
  // show the stretched screen-sized bitmap instead of the full-resolution original (#12).
  const [zoomMoving, setZoomMoving] = useState(false);
  // "⋯" menu holding the less common photo actions (Find similar, Move to Trash).
  const {
    open: actionsOpen,
    triggerProps,
    menuId,
    close: closeActions,
    dismiss: dismissActions,
  } = useActionMenu();
  useEffect(() => {
    dismissActions();
  }, [lightboxAssetId, isMobileViewport, dismissActions]);
  useEffect(() => {
    setZoomMoving(true);
    const t = window.setTimeout(() => setZoomMoving(false), 250);
    return () => window.clearTimeout(t);
  }, [zoom, pan]);

  if (!lightboxAssetId || !displayedAssetId) return null;

  const handleFindSimilar = () => {
    const label = titleText.trim() ? titleText.trim() : 'this photo';
    void useAppStore.getState().showSimilar(displayedAssetId, label);
  };

  const titleDetail = activeDetail ?? toolbarDetail;
  const titlePrimaryFile =
    titleDetail?.files.find((f) => f.file_role === 'primary') ?? titleDetail?.files[0];
  const titleText =
    titleDetail?.overrides?.title ||
    titleDetail?.summary.title ||
    titlePrimaryFile?.rel_path.split(/[\\/]/).pop() ||
    '\u00A0';

  const previewUrl = previewUrlFor(activeDetail?.playback.preview_url, displayedAssetId);
  const currentThumb = activeDetail?.playback.thumb_url;
  const thumbUrl = currentThumb?.includes('?v=') ? currentThumb : viewerThumbUrl(displayedAssetId);
  const previewIsReady = previewLoadedUrl === previewUrl || decodedUrlSet.has(previewUrl);
  const showUnderlay = !previewIsReady || underlayDismissedUrl !== previewUrl;
  const effectiveZoom = mediaStateAssetId === displayedAssetId ? zoom : 1;
  const effectivePan = mediaStateAssetId === displayedAssetId ? pan : ZERO_PAN;
  const usingHiRes = showOverlay && (rawDemosaic || effectiveZoom > 1.02);
  const rawSelected = hasRaw && (rawDemosaic || !companion);
  const rawResolution =
    rawSelected && usingHiRes && overlay && overlay.width > 0 && overlay.height > 0
      ? `RAW · ${overlay.width} × ${overlay.height} px`
      : null;
  const rawStatus = rawResolution ?? (rawSelected && hiResLoading ? 'Loading RAW…' : null);
  const liveVideoUrl = activeDetail?.playback.live_video_url ?? mediaLiveVideoUrl(displayedAssetId);
  const currentStackMember = stackMembers.find((m) => m.asset_id === displayedAssetId) ?? null;

  const zoomAtPoint = (clientX: number, clientY: number, targetZoom: number) => {
    setAnimateZoom(true);
    const rect = visiblePhoto()?.getBoundingClientRect();
    if (rect && rect.width > 0 && rect.height > 0) {
      const cx = rect.left + rect.width / 2;
      const cy = rect.top + rect.height / 2;
      const offsetX = clientX - cx;
      const offsetY = clientY - cy;
      setPan(
        clampPan(
          Math.round(-offsetX * (targetZoom - 1) * 0.75),
          Math.round(-offsetY * (targetZoom - 1) * 0.75),
          targetZoom,
        ),
      );
    } else {
      setPan(ZERO_PAN);
    }
    setZoom(targetZoom);
  };

  const handleTouchStart = (e: React.TouchEvent<HTMLDivElement>) => {
    lastTouchAtRef.current = Date.now();
    clearLongPress();
    gestureRef.current.ignoreTouch = false;

    const targetEl = e.target as HTMLElement | null;
    if (targetEl?.closest('button, a, input, select, textarea')) {
      gestureRef.current.ignoreTouch = true;
      gestureRef.current.lastTapAt = 0;
      return;
    }

    // For videos, allow horizontal swipe-left/right and swipe-down away from the bottom native
    // transport controls, while skipping pinch/double-tap zoom.
    if (isVideo) {
      if (e.touches.length !== 1) {
        gestureRef.current.ignoreTouch = true;
        return;
      }
      const t = e.touches[0];
      const videoEl = targetEl?.closest('video');
      if (videoEl) {
        const rect = videoEl.getBoundingClientRect();
        // Bottom 60px hosts native seek scrubber & play/fullscreen controls
        if (rect.height > 0 && t.clientY > rect.bottom - 60) {
          gestureRef.current.ignoreTouch = true;
          return;
        }
      }
      gestureRef.current.startX = t.clientX;
      gestureRef.current.startY = t.clientY;
      gestureRef.current.pinchStartDist = null;
      gestureRef.current.wasPinching = false;
      gestureRef.current.lastTapAt = 0;
      return;
    }

    if (e.touches.length === 2) {
      setAnimateZoom(false);
      gestureRef.current.lastTapAt = 0;
      gestureRef.current.pinchStartDist = touchDistance(e.touches[0], e.touches[1]);
      gestureRef.current.pinchStartZoom = zoom;
      gestureRef.current.wasPinching = true;
      return;
    }
    if (e.touches.length === 1) {
      const t = e.touches[0];
      const now = Date.now();
      const tapDist = Math.hypot(
        t.clientX - gestureRef.current.lastTapX,
        t.clientY - gestureRef.current.lastTapY,
      );
      if (now - gestureRef.current.lastTapAt < 300 && tapDist < 40) {
        gestureRef.current.lastTapAt = 0;
        if (zoom > 1.02) {
          setAnimateZoom(true);
          setZoom(1);
          setPan(ZERO_PAN);
        } else {
          zoomAtPoint(t.clientX, t.clientY, 2.25);
        }
        return;
      }
      gestureRef.current.lastTapAt = now;
      gestureRef.current.lastTapX = t.clientX;
      gestureRef.current.lastTapY = t.clientY;
      gestureRef.current.startX = t.clientX;
      gestureRef.current.startY = t.clientY;
      gestureRef.current.startPanX = pan.x;
      gestureRef.current.startPanY = pan.y;
      gestureRef.current.pinchStartDist = null;
      if (hasLiveClip && !isVideo) {
        gestureRef.current.longPressTimer = window.setTimeout(() => {
          touchLongPressLiveRef.current = true;
          setLiveVideoReady(false);
          setLivePlaying(true);
        }, 420);
      }
    }
  };

  const handleTouchMove = (e: React.TouchEvent<HTMLDivElement>) => {
    if (gestureRef.current.ignoreTouch) return;
    if (e.touches.length === 1) {
      const t = e.touches[0];
      const moved = Math.hypot(
        t.clientX - gestureRef.current.startX,
        t.clientY - gestureRef.current.startY,
      );
      if (moved > 10) {
        clearLongPress();
        gestureRef.current.lastTapAt = 0;
      }
    } else {
      clearLongPress();
      gestureRef.current.lastTapAt = 0;
    }
    if (isVideo) return;
    if (e.touches.length === 2 && gestureRef.current.pinchStartDist) {
      setAnimateZoom(false);
      const dist = touchDistance(e.touches[0], e.touches[1]);
      const scaleFactor = dist / gestureRef.current.pinchStartDist;
      const nextZoom = Math.min(4, Math.max(1, gestureRef.current.pinchStartZoom * scaleFactor));
      setZoom(nextZoom);
      if (nextZoom <= 1.02) {
        setPan(ZERO_PAN);
      } else {
        setPan((p) => clampPan(p.x, p.y, nextZoom));
      }
      return;
    }
    if (e.touches.length === 1 && zoom > 1.02 && !gestureRef.current.wasPinching) {
      setAnimateZoom(false);
      const t = e.touches[0];
      const dx = t.clientX - gestureRef.current.startX;
      const dy = t.clientY - gestureRef.current.startY;
      setPan(clampPan(gestureRef.current.startPanX + dx, gestureRef.current.startPanY + dy, zoom));
    }
  };

  const handleTouchEnd = (e: React.TouchEvent<HTMLDivElement>) => {
    lastTouchAtRef.current = Date.now();
    clearLongPress();
    if (gestureRef.current.ignoreTouch) {
      if (e.touches.length === 0) gestureRef.current.ignoreTouch = false;
      return;
    }
    if (touchLongPressLiveRef.current) {
      touchLongPressLiveRef.current = false;
      setLivePlaying(false);
      setLiveVideoReady(false);
      return;
    }
    if (gestureRef.current.pinchStartDist !== null || gestureRef.current.wasPinching) {
      gestureRef.current.pinchStartDist = null;
      if (e.touches.length === 1) {
        // Re-anchor remaining finger so lifting 1 finger after pinch never jumps pan
        const remaining = e.touches[0];
        gestureRef.current.startX = remaining.clientX;
        gestureRef.current.startY = remaining.clientY;
        gestureRef.current.startPanX = panRef.current.x;
        gestureRef.current.startPanY = panRef.current.y;
      }
      if (e.touches.length === 0) {
        gestureRef.current.wasPinching = false;
      }
      return;
    }
    if ((isVideo || zoom <= 1.02) && e.changedTouches.length === 1) {
      const t = e.changedTouches[0];
      const dx = t.clientX - gestureRef.current.startX;
      const dy = t.clientY - gestureRef.current.startY;
      const minRatio = isVideo ? 1.4 : 1.2;
      if (Math.abs(dx) > 55 && Math.abs(dx) > Math.abs(dy) * minRatio) {
        gestureRef.current.lastTapAt = 0;
        if (dx > 0) goPrev();
        else goNext();
      } else if (!infoOpen && dy > 92 && dy > Math.abs(dx) * 1.4) {
        gestureRef.current.lastTapAt = 0;
        closeLightbox();
      }
    }
  };

  const handleTouchCancel = () => {
    clearLongPress();
    if (touchLongPressLiveRef.current) {
      touchLongPressLiveRef.current = false;
      setLivePlaying(false);
      setLiveVideoReady(false);
    }
    gestureRef.current.pinchStartDist = null;
    gestureRef.current.wasPinching = false;
  };

  const handleMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    if (e.button !== 0 || isVideo) return;
    gestureRef.current.didDrag = false;
    gestureRef.current.startX = e.clientX;
    gestureRef.current.startY = e.clientY;
    gestureRef.current.startPanX = pan.x;
    gestureRef.current.startPanY = pan.y;
    if (zoom > 1.02) {
      setAnimateZoom(false);
      gestureRef.current.dragging = true;
      setIsDragging(true);
    }
  };

  const handleMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    if (!gestureRef.current.dragging || zoom <= 1.02) return;
    const dx = e.clientX - gestureRef.current.startX;
    const dy = e.clientY - gestureRef.current.startY;
    if (Math.hypot(dx, dy) > 4) {
      gestureRef.current.didDrag = true;
    }
    setPan(clampPan(gestureRef.current.startPanX + dx, gestureRef.current.startPanY + dy, zoom));
  };

  const handleMouseUp = () => {
    gestureRef.current.dragging = false;
    setIsDragging(false);
  };

  const handleImageClick = (e: React.MouseEvent<HTMLImageElement>) => {
    if (isVideo) return;
    // On touch devices, ignore synthetic click events after taps so single-tap never fights double-tap zoom
    if (Date.now() - lastTouchAtRef.current < 550) {
      return;
    }
    if (gestureRef.current.didDrag) {
      gestureRef.current.didDrag = false;
      return;
    }
    // The image box fills the stage; a click on the empty bars beside the photo doesn't zoom.
    if (zoom <= 1.02 && !isOverFittedImage(visiblePhoto() ?? e.currentTarget, e.clientX, e.clientY))
      return;
    setAnimateZoom(true);
    if (zoom > 1.02) {
      setZoom(1);
      setPan(ZERO_PAN);
      return;
    }
    zoomAtPoint(e.clientX, e.clientY, 2.25);
  };

  const handleWebDownloadClick = () => {
    if (!isTauri()) {
      notifyInfo('Starting download…');
    }
  };

  const handleNativeShare = async () => {
    if (!displayedAssetId || sharing) return;
    const targetAssetId = displayedAssetId;
    const knownSize = titlePrimaryFile?.file_size ?? 0;
    // Avoid buffering huge videos or RAW files (>25 MB) into mobile JS memory / expiring user activation
    const maxShareBytes = 25 * 1024 * 1024;
    if (isVideo || knownSize > maxShareBytes) {
      triggerAssetDownload(targetAssetId, activeDetail?.playback.original_url);
      notifyInfo('Starting download…');
      return;
    }
    const controller = new AbortController();
    shareAbortRef.current?.abort();
    shareAbortRef.current = controller;
    setSharing(true);
    try {
      const url = activeDetail?.playback.original_url || mediaOriginalUrl(targetAssetId);
      const res = await fetch(url, { credentials: 'include', signal: controller.signal });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      if (controller.signal.aborted || activeAssetIdRef.current !== targetAssetId) return;
      // A watched file may have grown since its details were read.
      const length = Number(res.headers.get('content-length'));
      if (!Number.isSafeInteger(length) || length <= 0 || length > maxShareBytes) {
        void res.body?.cancel().catch(() => {});
        triggerAssetDownload(targetAssetId, activeDetail?.playback.original_url);
        notifyInfo('Starting download…');
        return;
      }
      const blob = await res.blob();
      if (controller.signal.aborted || activeAssetIdRef.current !== targetAssetId) return;
      const rawName =
        titlePrimaryFile?.rel_path.split(/[\\/]/).pop() ||
        `${targetAssetId}.${primaryExt || 'jpg'}`;
      const file = new File([blob], rawName, { type: blob.type || 'image/jpeg' });
      if (navigator.canShare && navigator.canShare({ files: [file] })) {
        await navigator.share({ files: [file], title: rawName });
      } else {
        triggerAssetDownload(targetAssetId, activeDetail?.playback.original_url);
        notifyInfo('Starting download…');
      }
    } catch (err) {
      if (
        !controller.signal.aborted &&
        activeAssetIdRef.current === targetAssetId &&
        (err as { name?: string })?.name !== 'AbortError'
      ) {
        triggerAssetDownload(targetAssetId, activeDetail?.playback.original_url);
        notifyInfo('Starting download…');
      }
    } finally {
      if (shareAbortRef.current === controller) {
        shareAbortRef.current = null;
      }
      setSharing(false);
    }
  };

  const handleSheetTouchStart = (e: React.TouchEvent<HTMLDivElement>) => {
    if (!isMobileViewport || e.touches.length !== 1) return;
    if ((e.target as HTMLElement | null)?.closest('button, a, input, select, textarea')) return;
    sheetDragStartYRef.current = e.touches[0].clientY;
    sheetDragAtRef.current = Date.now();
    setSheetDragging(true);
  };

  const handleSheetTouchMove = (e: React.TouchEvent<HTMLDivElement>) => {
    if (sheetDragStartYRef.current === null || e.touches.length !== 1) return;
    const dy = Math.max(0, e.touches[0].clientY - sheetDragStartYRef.current);
    setSheetDragY(dy);
  };

  const handleSheetTouchEnd = () => {
    if (sheetDragStartYRef.current === null) return;
    const elapsed = Math.max(1, Date.now() - sheetDragAtRef.current);
    const velocity = sheetDragY / elapsed;
    const shouldClose = sheetDragY > 72 || (sheetDragY > 28 && velocity > 0.45);
    sheetDragStartYRef.current = null;
    setSheetDragging(false);
    setSheetDragY(0);
    if (shouldClose) {
      setInfoOpen(false);
    }
  };

  const handleMediaContextMenu = (e: React.MouseEvent) => {
    // On touch screens a long press is hold-to-play for Live Photos, not a menu; other photos
    // keep the phone's own image menu.
    if (typeof window.matchMedia === 'function' && window.matchMedia('(pointer: coarse)').matches) {
      if (!(hasLiveClip && !isVideo)) return;
      e.preventDefault();
      return;
    }
    if (!displayedAssetId) return;
    openContextMenu(e, [
      ...(stackMembers.length > 1
        ? [
            {
              id: 'lb-compare',
              label: 'Toggle Before / After Version',
              icon: <Layers size={14} />,
              shortcut: '\\',
              onSelect: () => toggleBeforeAfterVersion(),
            },
            ...(canMutate &&
            currentStackGroupId &&
            currentStackMember &&
            !currentStackMember.is_cover
              ? [
                  {
                    id: 'lb-set-cover',
                    label: 'Set This Version as Cover',
                    icon: <Check size={14} />,
                    onSelect: () => void handleSetAsStackCover(),
                  },
                ]
              : []),
            ...(canMutate && currentStackGroupId
              ? [
                  {
                    id: 'lb-unstack',
                    label: 'Remove Version from Stack',
                    icon: <Unlink size={14} />,
                    onSelect: () => void handleRemoveFromStack(),
                  },
                ]
              : []),
            { type: 'separator' as const, id: 'lb-sep-stack' },
          ]
        : []),
      ...(!isVideo
        ? [
            {
              id: 'lb-zoom',
              label: zoom > 1.02 ? 'Fit photo to window' : 'Zoom in to 2.25×',
              icon: <ZoomIn size={14} />,
              onSelect: () => {
                setAnimateZoom(true);
                if (zoom > 1.02) {
                  setZoom(1);
                  setPan({ x: 0, y: 0 });
                } else {
                  setZoom(2.25);
                  setPan({ x: 0, y: 0 });
                }
              },
            },
          ]
        : []),
      ...(canMutate && activeDetail
        ? [
            {
              id: 'lb-fav',
              label: activeDetail.summary.is_favorite
                ? 'Remove from Favorites'
                : 'Add to Favorites',
              icon: <Star size={14} />,
              shortcut: 'F',
              onSelect: () => handleToggleFavorite(),
            },
          ]
        : []),
      {
        id: 'lb-info',
        label: infoOpen ? 'Hide Details' : 'Inspect Details',
        icon: <Info size={14} />,
        shortcut: 'I',
        onSelect: () => setInfoOpen((prev) => !prev),
      },
      {
        id: 'lb-download',
        label: 'Download Original',
        icon: <Download size={14} />,
        onSelect: () => {
          triggerAssetDownload(displayedAssetId, activeDetail?.playback.original_url);
        },
      },
      ...(canMutate
        ? [
            { type: 'separator' as const, id: 'lb-sep-del' },
            {
              id: 'lb-trash',
              label: 'Move to Trash',
              icon: <Trash2 size={14} />,
              danger: true,
              onSelect: () => handleMoveToTrash(),
            },
          ]
        : []),
    ]);
  };

  const subtitleText = titleDetail
    ? [
        rawStatus,
        formatDateTime(titleDetail.summary.capture_at_ms),
        titleDetail.photo_meta?.focal_length_mm != null &&
        titleDetail.photo_meta.focal_length_mm > 0
          ? `${Math.round(titleDetail.photo_meta.focal_length_mm)}mm`
          : null,
        titleDetail.photo_meta?.aperture_f != null && titleDetail.photo_meta.aperture_f > 0
          ? `f/${Number(titleDetail.photo_meta.aperture_f.toFixed(1))}`
          : null,
        titleDetail.photo_meta?.shutter_speed_sec != null &&
        titleDetail.photo_meta.shutter_speed_sec > 0
          ? titleDetail.photo_meta.shutter_speed_sec >= 1
            ? `${Number(titleDetail.photo_meta.shutter_speed_sec.toFixed(1))}s`
            : `1/${Math.max(1, Math.round(1 / titleDetail.photo_meta.shutter_speed_sec))}s`
          : null,
        titleDetail.photo_meta?.iso != null && titleDetail.photo_meta.iso > 0
          ? `ISO ${titleDetail.photo_meta.iso}`
          : null,
        lightboxAssetIds.length > 1 && currentIndex >= 0
          ? `${currentIndex + 1} / ${lightboxAssetIds.length}`
          : null,
      ]
        .filter(Boolean)
        .join(' · ')
    : lightboxAssetIds.length > 1 && currentIndex >= 0
      ? `${currentIndex + 1} / ${lightboxAssetIds.length}`
      : '\u00A0';

  const isFav = Boolean(activeDetail?.summary.is_favorite);
  const nativeShareAvailable = canUseNativeWebShare();

  return (
    <div
      ref={overlayRef}
      tabIndex={-1}
      className="lightbox-overlay"
      role="dialog"
      aria-modal="true"
      aria-label="Media lightbox"
    >
      <div className="lightbox-toolbar" data-tauri-drag-region="deep">
        <div className="row lightbox-toolbar-left" style={{ gap: 10, minWidth: 0, flex: '1 1 0%' }}>
          <button
            type="button"
            className="icon-button lightbox-close-btn"
            aria-label="Close lightbox"
            title="Close (Esc)"
            onClick={closeLightbox}
          >
            <X size={16} />
          </button>
          <div
            style={{
              minWidth: 0,
              minHeight: 31,
              display: 'flex',
              flexDirection: 'column',
              justifyContent: 'center',
            }}
          >
            <div
              style={{
                fontSize: 13,
                fontWeight: 600,
                lineHeight: 1.25,
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
              }}
            >
              {titleText}
            </div>
            <div
              className="view-subtitle"
              title={subtitleText || undefined}
              style={{
                marginTop: 0,
                fontSize: 11,
                lineHeight: 1.3,
                fontVariantNumeric: 'tabular-nums',
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
              }}
            >
              {subtitleText}
            </div>
          </div>
        </div>

        <div className="row lightbox-toolbar-actions">
          {stackMembers.length > 1 && !isVideo && (
            <div
              className="lightbox-version-switcher"
              role="group"
              aria-label="Photo stack versions"
            >
              {stackMembers.map((member) => {
                const isSelected = member.asset_id === displayedAssetId;
                const label = formatStackVersionLabel(member, stackMembers);
                const tip = `${label}${member.is_cover ? ' (Cover)' : ''} · ${member.folder_name}/${member.rel_path}${member.software ? ` · ${member.software}` : ''} (\\ to compare)`;
                return (
                  <button
                    key={member.asset_id}
                    type="button"
                    className={`lightbox-version-btn${isSelected ? ' is-active' : ''}`}
                    aria-pressed={isSelected}
                    title={tip}
                    onClick={() => switchStackVersion(member.asset_id)}
                  >
                    {label}
                  </button>
                );
              })}
            </div>
          )}

          {stackMembers.length <= 1 && hasRaw && !isVideo && (
            <div className="row" style={{ gap: 4 }} role="group" aria-label="RAW tier toggle">
              <button
                type="button"
                className={`lightbox-pill-btn${!rawDemosaic ? ' is-active' : ''}`}
                aria-pressed={!rawDemosaic}
                onClick={() => setRawDemosaic(false)}
              >
                {isMobileViewport && companion ? companion.extension.toUpperCase() : 'Preview'}
              </button>
              <button
                type="button"
                className={`lightbox-pill-btn${rawDemosaic ? ' is-active' : ''}`}
                aria-pressed={rawDemosaic}
                title={
                  rawResolution ??
                  'View the RAW at its best available resolution. Some cameras use an embedded preview.'
                }
                onClick={() => setRawDemosaic(true)}
              >
                RAW
              </button>
            </div>
          )}

          {hasLiveClip && !isVideo && (
            <button
              type="button"
              className={`lightbox-live-badge${livePlaying ? ' is-playing' : ''}`}
              aria-pressed={livePlaying}
              onClick={() => {
                setLivePlaying((prev) => {
                  if (prev) setLiveVideoReady(false);
                  return !prev;
                });
              }}
            >
              <Play size={11} fill="currentColor" />
              <span>{activeDetail?.summary.kind === 'motion_photo' ? 'MOTION' : 'LIVE'}</span>
            </button>
          )}

          {isMobileViewport && !isVideo && effectiveZoom > 1.02 && (
            <span
              className={`lightbox-pill-btn${hiResLoading ? ' is-loading-hd' : ''}`}
              role="status"
              aria-label={
                rawStatus ??
                (hiResLoading
                  ? 'Loading full original resolution'
                  : usingHiRes && !rawSelected
                    ? 'Viewing full original resolution'
                    : `Zoom ${effectiveZoom.toFixed(1)}×`)
              }
            >
              {rawSelected
                ? `${effectiveZoom.toFixed(1)}×`
                : hiResLoading
                  ? 'HD…'
                  : usingHiRes
                    ? 'HD'
                    : `${effectiveZoom.toFixed(1)}×`}
            </span>
          )}

          {!isMobileViewport && (
            <>
              {!isVideo && (
                <button
                  type="button"
                  className={`lightbox-pill-btn lightbox-zoom-btn${effectiveZoom > 1.02 ? ' is-active' : ''}${hiResLoading ? ' is-loading-hd' : ''}`}
                  aria-pressed={effectiveZoom > 1.02}
                  aria-label={effectiveZoom > 1.02 ? 'Fit photo to window' : 'Zoom in to 2.5×'}
                  title={
                    rawStatus ??
                    (hiResLoading
                      ? 'Loading full original resolution…'
                      : usingHiRes && !rawSelected
                        ? 'Viewing full original resolution'
                        : effectiveZoom > 1.02
                          ? 'Fit photo to window'
                          : 'Zoom in to 2.5×')
                  }
                  onClick={togglePixelPeepZoom}
                >
                  <ZoomIn size={13} />
                  <span>{effectiveZoom > 1.02 ? `${effectiveZoom.toFixed(1)}×` : 'Fit'}</span>
                </button>
              )}

              {canMutate && (
                <button
                  type="button"
                  className="icon-button"
                  disabled={!activeDetail}
                  aria-label={isFav ? 'Remove favorite' : 'Favorite'}
                  aria-pressed={isFav}
                  style={isFav ? { color: '#f2cf6b' } : undefined}
                  onClick={() => void handleToggleFavorite()}
                >
                  <Star size={16} fill={isFav ? 'currentColor' : 'none'} />
                </button>
              )}

              <a
                className="icon-button"
                href={mediaDownloadUrl(displayedAssetId, activeDetail?.playback.original_url)}
                download
                aria-label="Download original"
                title="Download original"
                onClick={handleWebDownloadClick}
              >
                <Download size={16} />
              </a>

              <div className="lightbox-menu-wrap">
                <button
                  type="button"
                  className="icon-button"
                  aria-label="More photo actions"
                  title="More"
                  {...triggerProps}
                >
                  <MoreHorizontal size={16} />
                </button>
                {actionsOpen && (
                  <LightboxActionsMenu
                    canMutate={canMutate}
                    trashing={trashing}
                    id={menuId}
                    onClose={closeActions}
                    onFindSimilar={handleFindSimilar}
                    onTrash={() => void handleMoveToTrash()}
                  />
                )}
              </div>

              <button
                type="button"
                className={`lightbox-pill-btn${infoOpen ? ' is-active' : ''}`}
                aria-label="Toggle info"
                aria-pressed={infoOpen}
                onClick={() => setInfoOpen((prev) => !prev)}
              >
                <Info size={14} />
                <span>Info</span>
              </button>
            </>
          )}
        </div>
        {showWindowsCaption && <WindowsCaptionButtons />}
      </div>

      <div className="lightbox-body">
        <div
          ref={stageRef}
          className={`lightbox-stage${isVideo ? ' is-video' : ''}${hasLiveClip && !isVideo ? ' is-live' : ''}`}
          onTouchStart={handleTouchStart}
          onTouchMove={handleTouchMove}
          onTouchEnd={handleTouchEnd}
          onTouchCancel={handleTouchCancel}
          onMouseDown={handleMouseDown}
          onMouseMove={handleMouseMove}
          onMouseUp={handleMouseUp}
          onMouseLeave={handleMouseUp}
          onContextMenu={handleMediaContextMenu}
        >
          {hasPrev && (
            <button
              type="button"
              className="lightbox-nav-btn is-prev"
              aria-label="Previous item"
              onClick={goPrev}
            >
              <ChevronLeft size={20} />
            </button>
          )}

          {/* Outgoing slide layer for simultaneous cross-slide photo-to-photo transitions */}
          {exitingSlide && (
            <div
              key={exitingSlide.key}
              className={`lightbox-media-frame is-exiting-${exitingSlide.dir}`}
              aria-hidden="true"
            >
              <div className="lightbox-zoom-surface">
                <img
                  className="lightbox-media lightbox-media-underlay"
                  src={exitingSlide.thumbUrl}
                  alt=""
                  draggable={false}
                />
                <img
                  className="lightbox-media"
                  src={exitingSlide.previewUrl}
                  alt=""
                  draggable={false}
                />
              </div>
            </div>
          )}

          {error ? (
            <div className="lightbox-recovery is-details">
              <span role="alert">{error}</span>
              <button className="button" type="button" onClick={retryDetails}>
                Retry details
              </button>
            </div>
          ) : isVideo && activeDetail ? (
            <div key={displayedAssetId} className={`lightbox-media-frame is-nav-${navDir}`}>
              <VideoPlayer
                playback={activeDetail.playback}
                posterUrl={activeDetail.playback.preview_url ?? mediaThumbUrl(displayedAssetId)}
                initialTimestampSec={lightboxInitialTimestampSec}
                className="lightbox-media"
              />
            </div>
          ) : (
            <div key={displayedAssetId} className={`lightbox-media-frame is-nav-${navDir}`}>
              <div
                className="lightbox-zoom-surface"
                style={{
                  // A 2D transform, and `will-change` only while moving: once still, the surface
                  // is redrawn at its zoomed size so the full-resolution image shows sharp. A 3D
                  // transform or a lasting `will-change` keeps a 1x bitmap stretched instead.
                  transform: `translate(${effectivePan.x}px, ${effectivePan.y}px) scale(${effectiveZoom})`,
                  transition: animateZoom
                    ? 'transform 220ms cubic-bezier(0.22, 1, 0.36, 1)'
                    : 'none',
                  willChange: zoomMoving ? 'transform' : 'auto',
                }}
              >
                {/* Instant cached grid thumbnail underlay stays mounted until preview fade finishes */}
                {showUnderlay && !showOverlay && (
                  <img
                    className="lightbox-media lightbox-media-underlay"
                    src={thumbUrl}
                    alt=""
                    aria-hidden="true"
                    draggable={false}
                    decoding="sync"
                  />
                )}

                {/* Stable base preview image: NEVER swaps src during zoom-in/out or RAW toggles */}
                <img
                  key={`preview-${previewRetry.attempt}`}
                  ref={imgRef}
                  className="lightbox-media"
                  src={previewRetry.src ?? previewUrl}
                  alt={titleText}
                  draggable={false}
                  decoding="async"
                  onClick={handleImageClick}
                  onLoad={(e) => {
                    const el = e.currentTarget;
                    if (el.naturalWidth <= 0) return;
                    const reveal = () => {
                      if (imgRef.current !== el || el.getAttribute('src') !== previewRetry.src)
                        return;
                      decodedUrlSet.add(previewUrl);
                      setPreviewFailure(null);
                      setPreviewLoadedUrl(previewUrl);
                    };
                    if (typeof el.decode === 'function') {
                      el.decode().then(reveal, reveal);
                    } else {
                      reveal();
                    }
                  }}
                  onError={() => {
                    releasePreview(previewUrl);
                    setPreviewLoadedUrl(null);
                    setPreviewFailure(previewUrl);
                  }}
                  onTransitionEnd={(e) => {
                    if (e.propertyName === 'opacity' && previewIsReady) {
                      setUnderlayDismissedUrl(previewUrl);
                    }
                  }}
                  style={{
                    cursor: effectiveZoom > 1.02 ? (isDragging ? 'grabbing' : 'grab') : 'zoom-in',
                    opacity: previewIsReady && !showOverlay ? 1 : 0,
                    transition: showUnderlay || showOverlay ? 'opacity 140ms ease-out' : 'none',
                  }}
                />

                {/* Use the decoded layer alone so another crop cannot show through the bars. */}
                {activeOverlayUrl && (
                  <img
                    key={`original-${activeOverlayUrl}-${overlayRetry.attempt}`}
                    ref={showOverlay ? visibleOverlayRef : undefined}
                    data-testid="lightbox-hires-layer"
                    className="lightbox-media lightbox-media-overlay"
                    src={overlayRetry.src ?? activeOverlayUrl}
                    alt=""
                    aria-hidden="true"
                    draggable={false}
                    decoding="async"
                    onLoad={(e) => {
                      const el = e.currentTarget;
                      const url = activeOverlayUrl;
                      const reveal = () => {
                        if (el.isConnected && readyOverlayUrlRef.current === url) {
                          setDecodedOverlay({
                            url,
                            width: el.naturalWidth,
                            height: el.naturalHeight,
                          });
                          setOverlayFailure(null);
                        }
                      };
                      if (typeof el.decode === 'function') {
                        el.decode().then(reveal, reveal);
                      } else {
                        reveal();
                      }
                    }}
                    onError={() => {
                      setDecodedOverlay(null);
                      setOverlayFailure(activeOverlayUrl);
                    }}
                    style={{
                      opacity: showOverlay ? 1 : 0,
                    }}
                  />
                )}

                {/* Live Photo video fades in ONLY once playback frame is ready (zero black flash) */}
                {livePlaying && hasLiveClip && (
                  <video
                    className="lightbox-media lightbox-media-overlay"
                    src={liveVideoUrl}
                    poster={previewUrl}
                    playsInline
                    muted
                    autoPlay
                    loop
                    onPlaying={() => setLiveVideoReady(true)}
                    style={{
                      opacity: liveVideoReady ? 1 : 0,
                    }}
                  />
                )}
              </div>
            </div>
          )}

          {!error &&
            !isVideo &&
            !livePlaying &&
            (previewFailure === previewUrl && !usingHiRes ? (
              <div className="lightbox-recovery">
                <span role="status">
                  {previewRetry.waiting
                    ? 'Check the original and try again in a moment.'
                    : 'Preview unavailable.'}
                </span>
                <button
                  disabled={previewRetry.waiting}
                  type="button"
                  className="button"
                  onClick={() => {
                    overlayRef.current?.focus({ preventScroll: true });
                    setPreviewFailure(null);
                    previewRetry.request();
                  }}
                >
                  Retry preview
                </button>
              </div>
            ) : wantsOverlay && overlayFailure && overlayFailure === activeOverlayUrl ? (
              <div className="lightbox-recovery">
                <span role="status">
                  {overlayRetry.waiting
                    ? 'Check the original and try again in a moment.'
                    : 'Full resolution unavailable.'}
                </span>
                <button
                  disabled={overlayRetry.waiting}
                  type="button"
                  className="button"
                  onClick={() => {
                    overlayRef.current?.focus({ preventScroll: true });
                    setOverlayFailure(null);
                    overlayRetry.request();
                  }}
                >
                  Retry full resolution
                </button>
              </div>
            ) : null)}
          {hasNext && (
            <button
              type="button"
              className="lightbox-nav-btn is-next"
              aria-label="Next item"
              onClick={goNext}
            >
              <ChevronRight size={20} />
            </button>
          )}
        </div>

        {/* Dimmed backdrop scrim for tablet right-drawer & mobile bottom sheet */}
        <div
          className={`lightbox-info-scrim${infoOpen ? ' is-open' : ''}`}
          aria-hidden="true"
          onClick={() => setInfoOpen(false)}
        />

        <aside
          ref={infoDrawerRef}
          className={`inspector-drawer lightbox-info-drawer${infoOpen ? ' is-open' : ''}${sheetDragging ? ' is-dragging' : ''}`}
          aria-label="Lightbox asset inspector"
          aria-hidden={!infoOpen}
          style={
            isMobileViewport && infoOpen && sheetDragY > 0
              ? { transform: `translate3d(0, ${sheetDragY}px, 0)` }
              : undefined
          }
        >
          <div
            className="lightbox-sheet-handle"
            onTouchStart={handleSheetTouchStart}
            onTouchMove={handleSheetTouchMove}
            onTouchEnd={handleSheetTouchEnd}
            onTouchCancel={handleSheetTouchEnd}
          >
            <span className="lightbox-sheet-grabber" />
          </div>
          <div
            className="inspector-heading"
            onTouchStart={handleSheetTouchStart}
            onTouchMove={handleSheetTouchMove}
            onTouchEnd={handleSheetTouchEnd}
            onTouchCancel={handleSheetTouchEnd}
          >
            <span>Details</span>
            <button
              type="button"
              className="icon-button"
              aria-label="Close info drawer"
              onClick={() => setInfoOpen(false)}
            >
              <X size={15} />
            </button>
          </div>
          <div className="lightbox-info-scroll">
            {infoRendered && (
              <>
                {stackMembers.length > 1 && (
                  <div className="lightbox-stack-inspector-card">
                    <div
                      className="row"
                      style={{ justifyContent: 'space-between', marginBottom: 6 }}
                    >
                      <span className="row workspace-label" style={{ gap: 6 }}>
                        <Layers size={12} />
                        <span>Stacked Versions ({stackMembers.length})</span>
                      </span>
                      <span className="view-subtitle" style={{ marginTop: 0, fontSize: 11 }}>
                        Press \ to compare
                      </span>
                    </div>
                    <div className="stack" style={{ gap: 6 }}>
                      {stackMembers.map((member) => {
                        const isSelected = member.asset_id === displayedAssetId;
                        const label = formatStackVersionLabel(member, stackMembers);
                        return (
                          <button
                            key={member.asset_id}
                            type="button"
                            className={`lightbox-stack-member-row${isSelected ? ' is-active' : ''}`}
                            onClick={() => switchStackVersion(member.asset_id)}
                          >
                            <div style={{ minWidth: 0, textAlign: 'left' }}>
                              <div className="row" style={{ gap: 6 }}>
                                <strong style={{ fontSize: 12 }}>{label}</strong>
                                {member.is_cover && (
                                  <span className="lightbox-stack-cover-tag">Cover</span>
                                )}
                              </div>
                              <div
                                className="view-subtitle"
                                style={{
                                  marginTop: 1,
                                  fontSize: 11,
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                }}
                              >
                                {member.folder_name} / {member.filename}
                              </div>
                            </div>
                            <span
                              className="view-subtitle"
                              style={{ marginTop: 0, fontSize: 11, flexShrink: 0 }}
                            >
                              {member.extension.toUpperCase()}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                    {canMutate && currentStackGroupId && (
                      <div className="row" style={{ gap: 6, marginTop: 8, flexWrap: 'wrap' }}>
                        {currentStackMember && !currentStackMember.is_cover && (
                          <button
                            type="button"
                            className="button"
                            style={{ fontSize: 11, padding: '4px 9px' }}
                            onClick={() => void handleSetAsStackCover()}
                          >
                            <Check size={12} />
                            Set as Cover
                          </button>
                        )}
                        <button
                          type="button"
                          className="button button-quiet"
                          style={{ fontSize: 11, padding: '4px 9px' }}
                          onClick={() => void handleRemoveFromStack()}
                        >
                          <Unlink size={12} />
                          Unstack
                        </button>
                      </div>
                    )}
                  </div>
                )}
                <AssetInspector
                  assetId={displayedAssetId}
                  initialDetail={activeDetail}
                  loadingInitialDetail={detailLoading}
                  initialError={error}
                  retryInitialDetail={retryDetails}
                  onAssetUpdated={handleInspectorAssetUpdated}
                />
              </>
            )}
          </div>
        </aside>
      </div>

      {/* Dedicated mobile bottom action bar with 44x44px touch targets & safe-area inset */}
      {isMobileViewport && (
        <nav className="lightbox-mobile-bar" aria-label="Photo actions">
          {canMutate && (
            <button
              type="button"
              className={`lightbox-mobile-action${isFav ? ' is-fav' : ''}`}
              disabled={!activeDetail}
              aria-label={isFav ? 'Remove favorite' : 'Favorite'}
              aria-pressed={isFav}
              onClick={() => void handleToggleFavorite()}
            >
              <Star size={19} fill={isFav ? 'currentColor' : 'none'} />
              <span>Favorite</span>
            </button>
          )}

          {nativeShareAvailable ? (
            <button
              type="button"
              className="lightbox-mobile-action"
              disabled={sharing}
              aria-label="Share"
              onClick={() => void handleNativeShare()}
            >
              <Share2 size={19} />
              <span>{sharing ? 'Preparing…' : 'Share'}</span>
            </button>
          ) : (
            <a
              className="lightbox-mobile-action"
              href={mediaDownloadUrl(displayedAssetId, activeDetail?.playback.original_url)}
              download
              aria-label="Download original"
              onClick={handleWebDownloadClick}
            >
              <Download size={19} />
              <span>Save</span>
            </a>
          )}

          <button
            type="button"
            className={`lightbox-mobile-action${infoOpen ? ' is-active' : ''}`}
            aria-label="Toggle info"
            aria-pressed={infoOpen}
            onClick={() => setInfoOpen((prev) => !prev)}
          >
            <Info size={19} />
            <span>Info</span>
          </button>

          <div className="lightbox-menu-wrap">
            <button
              type="button"
              className={`lightbox-mobile-action${actionsOpen ? ' is-active' : ''}`}
              aria-label="More photo actions"
              {...triggerProps}
            >
              <MoreHorizontal size={19} />
              <span>More</span>
            </button>
            {actionsOpen && (
              <LightboxActionsMenu
                canMutate={canMutate}
                trashing={trashing}
                id={menuId}
                onClose={closeActions}
                onFindSimilar={handleFindSimilar}
                onTrash={() => void handleMoveToTrash()}
              />
            )}
          </div>
        </nav>
      )}
    </div>
  );
};
