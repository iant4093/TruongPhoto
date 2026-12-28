import React, { Suspense, useCallback, useEffect, useRef, useState } from 'react';
import { LogOut, Search, Upload, UploadCloud, X } from 'lucide-react';
import { ContextMenuHost } from './components/ContextMenu';
import { PhotoMenuHost, photoAppItems, useContextMenuStore } from './components/PhotoMenu';
import { FeedbackHost } from './components/Feedback';
import { InspectorDrawer } from './components/InspectorDrawer';
import { Lightbox } from './components/Lightbox';
import { PageErrorBoundary } from './components/PageErrorBoundary';
import { SlideshowHost } from './components/Slideshow';
import { MobileTabBar } from './components/MobileTabBar';
import { SearchResultsView } from './components/SearchResultsView';
import { PhotoSidebar } from './components/PhotoSidebar';
import { UploadModal } from './components/UploadModal';
import { Badge } from './components/ui';
import { WindowsCaptionButtons, isWindowsPlatform } from './components/WindowControls';
import { PinGateView } from './components/views/PinGateView';
import { TimelineView } from './components/views/TimelineView';
import { dialogTriggerProps } from './lib/dialogFocus';
import { profileGeneration } from './lib/profileCache';
import { lazyPage } from './lib/lazyPage';
import { unloadAi } from './lib/api';
import { observeVisibility, pageHidden, trackDesktopVisibility } from './lib/pageVisibility';
import { UpdateNotice } from './components/UpdateNotice';
import { checkNativeUpdater, isTauri } from './lib/tauri';
import { notifyError, notifySuccess } from './store/feedback';
import { useAppStore } from './store/useAppStore';
import type { NavTab } from './types/api';
import { SkeletonList } from './components/Skeleton';
import { WhatsNewNotice } from './components/WhatsNewNotice';
import { rememberPage } from './lib/lastPage';
import { useBatchEdits } from './store/batchEdits';
import { useAutoUpdateBusy } from './lib/autoUpdate';
import { useChatDrafts } from './store/chatDrafts';

// Views other than the timeline load the first time they are opened, keeping start-up small.
const AlbumsView = lazyPage(() =>
  import('./components/views/AlbumsView').then((m) => ({ default: m.AlbumsView })),
);
const ChatView = lazyPage(() =>
  import('./components/views/ChatView').then((m) => ({ default: m.ChatView })),
);
const DuplicatesView = lazyPage(() =>
  import('./components/views/DuplicatesView').then((m) => ({ default: m.DuplicatesView })),
);
const FavoritesView = lazyPage(() =>
  import('./components/views/FavoritesView').then((m) => ({ default: m.FavoritesView })),
);
const MapView = lazyPage(() =>
  import('./components/views/MapView').then((m) => ({ default: m.MapView })),
);
const MemoriesView = lazyPage(() =>
  import('./components/views/MemoriesView').then((m) => ({ default: m.MemoriesView })),
);
const PeopleView = lazyPage(() =>
  import('./components/views/PeopleView').then((m) => ({ default: m.PeopleView })),
);
const SettingsView = lazyPage(() =>
  import('./components/views/SettingsView').then((m) => ({ default: m.SettingsView })),
);
const SetupWizardView = lazyPage(() =>
  import('./components/views/SetupWizardView').then((m) => ({ default: m.SetupWizardView })),
);
const TrashView = lazyPage(() =>
  import('./components/views/TrashView').then((m) => ({ default: m.TrashView })),
);

/** Pages fetched in the background once the app is idle, so opening them never flashes
 * "Loading…". (The map stays on demand: it is large and hidden for most libraries.) */
const PRELOADED_PAGES = [
  PeopleView,
  AlbumsView,
  MemoriesView,
  DuplicatesView,
  ChatView,
  SettingsView,
  TrashView,
  FavoritesView,
];

const nativeMacTitlebar = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

const MEDIA_GRID_TABS = new Set<NavTab>(['timeline', 'people', 'albums', 'favorites']);
const UPLOAD_TABS = new Set<NavTab>(['timeline', 'albums', 'favorites']);

const NAV_TITLES: Record<NavTab, string> = {
  timeline: 'Timeline',
  chat: 'Ask AI',
  people: 'People',
  albums: 'Albums',
  favorites: 'Favorites',
  map: 'Map',
  memories: 'Memories',
  duplicates: 'Clean up',
  trash: 'Recently Deleted',
  settings: 'Settings',
};

const SearchOmnibar: React.FC<{
  inputRef: React.RefObject<HTMLInputElement | null>;
  pickingPeople: boolean;
}> = ({ inputRef, pickingPeople }) => {
  const label = pickingPeople ? 'Find people' : 'Search library';
  const searchQuery = useAppStore((s) => s.searchQuery);
  const searchActive = useAppStore((s) => s.searchActive);
  const setSearchQuery = useAppStore((s) => s.setSearchQuery);
  const runSearch = useAppStore((s) => s.runSearch);
  const clearSearch = useAppStore((s) => s.clearSearch);

  return (
    <form
      className="omnibar"
      onSubmit={(e) => {
        e.preventDefault();
        // The People picker already filters as the user types. Leaving the
        // workspace on Enter would discard every profile selected so far.
        if (pickingPeople) {
          inputRef.current?.blur();
          return;
        }
        void runSearch({
          query: searchQuery.trim() || null,
          // Reset chat-only filters not exposed in SearchFilterBar while preserving
          // user-selected SearchFilterBar EXIF/orientation/camera/date/person filters.
          ocr_query: undefined,
          exclude_person_ids: undefined,
          has_people: undefined,
          min_faces: undefined,
          max_faces: undefined,
          aperture_min_f: undefined,
          iso_max: undefined,
          shutter_speed_min_sec: undefined,
          shutter_speed_max_sec: undefined,
          sort_by: undefined,
          exclude_geo_query: undefined,
          exclude_kind: undefined,
          offset: 0,
        }).catch((err) => notifyError(err, 'Search failed'));
      }}
    >
      <div className="omnibar-field">
        <label className="omnibar-entry">
          <Search size={14} aria-hidden="true" />
          <input
            ref={inputRef}
            type="search"
            aria-label={label}
            placeholder={`${label}…`}
            enterKeyHint={pickingPeople ? 'done' : 'search'}
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                e.nativeEvent.stopImmediatePropagation();
                if (searchActive || searchQuery) clearSearch();
                else inputRef.current?.blur();
              }
            }}
          />
        </label>
        {(searchQuery || searchActive) && (
          <button
            type="button"
            className="icon-button"
            style={{ width: 28, height: 28 }}
            aria-label="Clear search"
            onClick={(e) => {
              clearSearch();
              if (pickingPeople || e.detail === 0) inputRef.current?.focus();
            }}
          >
            <X size={13} />
          </button>
        )}
        <span className="omnibar-shortcut" aria-hidden="true">
          /
        </span>
      </div>
    </form>
  );
};

export const App: React.FC = () => {
  const bootstrapping = useAppStore((s) => s.bootstrapping);
  const bootstrapError = useAppStore((s) => s.bootstrapError);
  const sessionChanged = useAppStore((s) => s.sessionChanged);
  const signOutState = useAppStore((s) => s.signOutState);
  const profile = profileGeneration();
  const initialized = useAppStore((s) => s.initialized);
  const authenticated = useAppStore((s) => s.authenticated);
  const hasDrafts = useChatDrafts((s) =>
    Array.from(s.drafts.values()).some((text) => text.trim().length > 0),
  );

  useEffect(() => {
    if (isTauri()) return trackDesktopVisibility();
  }, []);

  // Once signed in and idle, fetch the other pages' code one by one in the background.
  useEffect(() => {
    if (!authenticated) return;
    const saveData =
      typeof navigator !== 'undefined' &&
      (navigator as Navigator & { connection?: { saveData?: boolean } }).connection?.saveData;
    if (saveData) return;
    let cancelled = false;
    const run = async () => {
      for (const page of PRELOADED_PAGES) {
        if (cancelled || pageHidden()) return;
        await page.preload();
      }
    };
    const idle = (cb: () => void) =>
      typeof window.requestIdleCallback === 'function'
        ? window.requestIdleCallback(cb, { timeout: 4000 })
        : window.setTimeout(cb, 1500);
    const handle = idle(() => void run());
    return () => {
      cancelled = true;
      if (typeof window.cancelIdleCallback === 'function') window.cancelIdleCallback(handle);
      else window.clearTimeout(handle);
    };
  }, [authenticated]);
  const user = useAppStore((s) => s.user);
  useEffect(() => {
    if (!isTauri() || user?.role !== 'admin') return;
    return observeVisibility(() => {
      if (pageHidden()) void unloadAi(true).catch(() => {});
    });
  }, [user?.role]);
  const activeNav = useAppStore((s) => s.activeNav);
  const inspectorOpen = useAppStore((s) => s.inspectorOpen);
  const searchActive = useAppStore((s) => s.searchActive);
  const uploadModalOpen = useAppStore((s) => s.uploadModalOpen);
  const batchEditing = useBatchEdits((count) => count > 0);
  useAutoUpdateBusy(
    uploadModalOpen
      ? 'Finish or close the upload window'
      : batchEditing
        ? 'Wait for the library changes to finish'
        : hasDrafts
          ? 'Send or clear your unsent drafts in Ask AI'
          : null,
  );
  const lightboxAssetId = useAppStore((s) => s.lightboxAssetId);
  const wsConnected = useAppStore((s) => s.wsConnected);
  const activeJobCount = useAppStore((s) => Object.keys(s.activeJobs).length);
  const aiBusy = useAppStore((s) => s.aiBusy);

  const bootstrap = useAppStore((s) => s.bootstrap);
  const logout = useAppStore((s) => s.logout);
  const setActiveNav = useAppStore((s) => s.setActiveNav);
  // Map is shown only once the library has a photo with a location.
  const hasLocations = useAppStore((s) =>
    s.systemInfo ? s.systemInfo.stats.has_locations === true : null,
  );
  const selectAsset = useAppStore((s) => s.selectAsset);
  const setInspectorOpen = useAppStore((s) => s.setInspectorOpen);
  const toggleInspector = useAppStore((s) => s.toggleInspector);
  const setUploadModalOpen = useAppStore((s) => s.setUploadModalOpen);

  const uploadFolders = useAppStore((s) => s.folders);
  // Contributors upload into the shared uploads folder only once an admin has given them it
  // (their folder list then includes it); admins can always upload.
  const canUpload =
    user?.role === 'admin' ||
    (user?.role === 'contributor' && uploadFolders.some((f) => f.is_managed_uploads));
  const showSearchOmnibar = searchActive || MEDIA_GRID_TABS.has(activeNav);
  const showUploadControl = canUpload && (searchActive || UPLOAD_TABS.has(activeNav));
  const hideWorkspaceHeader = !searchActive && activeNav === 'chat';

  const [pickingPeople, setPickingPeople] = useState(false);
  const [windowDragActive, setWindowDragActive] = useState(false);
  const [droppedFiles, setDroppedFiles] = useState<File[]>([]);
  const [isMobileViewport, setIsMobileViewport] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 767px)').matches
      : false,
  );
  const dragDepthRef = useRef(0);

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 767px)');
    const onChange = (e: MediaQueryListEvent) => setIsMobileViewport(e.matches);
    setIsMobileViewport(mq.matches);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  const searchInputRef = useRef<HTMLInputElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const wasInspectorOpen = useRef(false);
  const prevNavRef = useRef<NavTab>(activeNav);
  const lastNonChatNavRef = useRef<NavTab>('timeline');

  useEffect(() => {
    if (activeNav === 'map' && hasLocations === false) setActiveNav('timeline');
  }, [activeNav, hasLocations, setActiveNav]);

  useEffect(() => {
    rememberPage(activeNav);
    if (prevNavRef.current !== activeNav) {
      if (prevNavRef.current !== 'chat') {
        lastNonChatNavRef.current = prevNavRef.current;
      }
      prevNavRef.current = activeNav;
    }
  }, [activeNav]);

  useEffect(() => {
    const stop = useAppStore.getState().observeSession();
    void bootstrap();
    return stop;
  }, [bootstrap]);

  // Reset stuck file-drag overlay if OS drag is cancelled outside the window
  useEffect(() => {
    const clearDrag = () => {
      dragDepthRef.current = 0;
      setWindowDragActive(false);
    };
    window.addEventListener('dragend', clearDrag);
    window.addEventListener('blur', clearDrag);
    return () => {
      window.removeEventListener('dragend', clearDrag);
      window.removeEventListener('blur', clearDrag);
    };
  }, []);

  // Lightweight browser history integration so mobile Back closes Lightbox (or its Info sheet first)
  // instead of leaving the web app, guarded against async window.history.back() close->reopen races.
  const lightboxHistoryPushedRef = useRef(false);
  const pendingProgrammaticBacksRef = useRef(0);
  useEffect(() => {
    if (isTauri() || typeof window === 'undefined' || typeof window.history === 'undefined') return;
    if (lightboxAssetId !== null && !lightboxHistoryPushedRef.current) {
      lightboxHistoryPushedRef.current = true;
      try {
        const prevState =
          window.history.state && typeof window.history.state === 'object'
            ? (window.history.state as Record<string, unknown>)
            : {};
        window.history.pushState({ ...prevState, tpLightbox: true }, '');
      } catch {
        // Ignore restricted history contexts
      }
    } else if (lightboxAssetId === null && lightboxHistoryPushedRef.current) {
      lightboxHistoryPushedRef.current = false;
      if ((window.history.state as { tpLightbox?: boolean } | null)?.tpLightbox) {
        pendingProgrammaticBacksRef.current += 1;
        try {
          window.history.back();
        } catch {
          pendingProgrammaticBacksRef.current = Math.max(
            0,
            pendingProgrammaticBacksRef.current - 1,
          );
        }
      }
    }
  }, [lightboxAssetId]);

  useEffect(() => {
    if (isTauri() || typeof window === 'undefined') return;
    const onPopState = () => {
      if (pendingProgrammaticBacksRef.current > 0) {
        pendingProgrammaticBacksRef.current -= 1;
        // If user reopened Lightbox before our async programmatic history.back() settled,
        // ensure the Lightbox history entry is present again.
        if (
          useAppStore.getState().lightboxAssetId !== null &&
          !(window.history.state as { tpLightbox?: boolean } | null)?.tpLightbox
        ) {
          lightboxHistoryPushedRef.current = true;
          try {
            const prevState =
              window.history.state && typeof window.history.state === 'object'
                ? (window.history.state as Record<string, unknown>)
                : {};
            window.history.pushState({ ...prevState, tpLightbox: true }, '');
          } catch {
            // Ignore
          }
        }
        return;
      }
      if (useAppStore.getState().lightboxAssetId !== null) {
        const ev = new CustomEvent('tp:lightbox-popstate', { cancelable: true });
        window.dispatchEvent(ev);
        if (ev.defaultPrevented) {
          // Lightbox handled Back (e.g. closed its Info sheet); re-arm the history entry.
          try {
            const prevState =
              window.history.state && typeof window.history.state === 'object'
                ? (window.history.state as Record<string, unknown>)
                : {};
            window.history.pushState({ ...prevState, tpLightbox: true }, '');
            lightboxHistoryPushedRef.current = true;
          } catch {
            // Ignore
          }
          return;
        }
        lightboxHistoryPushedRef.current = false;
        useAppStore.getState().closeLightbox();
      }
    };
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  // A profile switch can sign out and back in in a single render.
  useEffect(() => {
    setDroppedFiles([]);
    setWindowDragActive(false);
    dragDepthRef.current = 0;
    lastNonChatNavRef.current = 'timeline';
    openerRef.current = null;
    useContextMenuStore.getState().close();
  }, [profile]);

  // Surface a native toast when a desktop "Download Original" transfer finishes.
  useEffect(() => {
    if (!isTauri()) return;
    let unlisten: (() => void) | null = null;
    let active = true;
    void import('@tauri-apps/api/event')
      .then(({ listen }) =>
        listen<{ success: boolean; filename?: string | null; path?: string | null }>(
          'desktop-download-finished',
          (event) => {
            if (!active) return;
            const { success, filename } = event.payload ?? { success: false };
            if (success) {
              notifySuccess(
                filename ? `Saved ${filename} to Downloads` : 'Download saved to Downloads',
              );
            } else {
              notifyError('Could not complete file download.');
            }
          },
        ),
      )
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  // '/' focuses Omnibar when not typing in a control; Cmd/Ctrl+K jumps to Ask AI workspace;
  // Cmd+comma (Mac) or Ctrl+comma (Windows) opens Settings, like other desktop apps.
  useEffect(() => {
    if (!authenticated) return;
    const onKeyDown = (event: KeyboardEvent) => {
      const state = useAppStore.getState();
      if (
        state.lightboxAssetId !== null ||
        state.uploadModalOpen ||
        document.querySelector('[aria-modal="true"]') !== null
      ) {
        return;
      }
      if (
        (event.metaKey || event.ctrlKey) &&
        !event.altKey &&
        !event.shiftKey &&
        !event.repeat &&
        event.key === ','
      ) {
        event.preventDefault();
        setActiveNav('settings');
        return;
      }
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        const cur = state.activeNav;
        if (cur === 'chat' && !state.searchActive) {
          setActiveNav(lastNonChatNavRef.current || 'timeline');
        } else {
          setActiveNav('chat');
        }
        return;
      }
      if (event.key !== '/' || event.metaKey || event.ctrlKey || event.altKey) return;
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
      if (!searchInputRef.current) return;
      event.preventDefault();
      searchInputRef.current.focus();
    };
    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, [authenticated, setActiveNav]);

  useEffect(() => {
    if (inspectorOpen && !wasInspectorOpen.current) {
      closeButtonRef.current?.focus({ preventScroll: true });
    }
    wasInspectorOpen.current = inspectorOpen;
  }, [inspectorOpen]);

  const closeInspector = useCallback(() => {
    setInspectorOpen(false);
    selectAsset(null);
    const opener = openerRef.current;
    if (opener?.isConnected) opener.focus({ preventScroll: true });
  }, [selectAsset, setInspectorOpen]);

  const releaseDroppedFiles = useCallback(() => setDroppedFiles([]), []);
  const handleCloseUploadModal = useCallback(() => {
    setUploadModalOpen(false);
    setDroppedFiles([]);
  }, [setUploadModalOpen]);

  const macDesktop = isTauri() && nativeMacTitlebar;
  const winDesktop = isTauri() && windowsCaption;

  if (bootstrapping || signOutState === 'pending') {
    return (
      <main
        className={`app-window-frame auth-viewport${macDesktop ? ' native-titlebar' : ''}${winDesktop ? ' windows-caption' : ''}`}
        data-tauri-drag-region
      >
        {winDesktop && (
          <div className="windows-auth-chrome" data-tauri-drag-region>
            <WindowsCaptionButtons />
          </div>
        )}
        <div className="auth-shell">
          <div className="auth-header" role="status">
            <img src="/app-icon.png" width={36} height={36} alt="" />
            <h1>TruongPhoto</h1>
            <p>{signOutState === 'pending' ? 'Signing out…' : 'Connecting to library server…'}</p>
          </div>
        </div>
      </main>
    );
  }

  if ((bootstrapError || sessionChanged || signOutState === 'unconfirmed') && !authenticated) {
    return (
      <main
        className={`app-window-frame auth-viewport${macDesktop ? ' native-titlebar' : ''}${winDesktop ? ' windows-caption' : ''}`}
        data-tauri-drag-region
      >
        {winDesktop && (
          <div className="windows-auth-chrome" data-tauri-drag-region>
            <WindowsCaptionButtons />
          </div>
        )}
        <div className="auth-shell">
          <div className="auth-header">
            <img src="/app-icon.png" width={36} height={36} alt="" />
            <h1>TruongPhoto</h1>
            <p>
              {sessionChanged
                ? 'Your session changed'
                : signOutState
                  ? 'Sign-out not confirmed'
                  : 'Unable to reach the local server.'}
            </p>
          </div>
          <div className="card card-body stack">
            <div
              className={sessionChanged ? undefined : 'error-banner'}
              role={sessionChanged ? 'status' : 'alert'}
              style={{ marginBottom: 4 }}
            >
              {sessionChanged
                ? 'Your profile or folder access changed. Reopen the library to see what’s available, or sign out.'
                : signOutState
                  ? 'The library is hidden in this window. The server may still have you signed in. Reconnect and retry before leaving a shared device.'
                  : bootstrapError}
            </div>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void (signOutState ? logout() : bootstrap())}
            >
              {sessionChanged
                ? 'Open library'
                : signOutState
                  ? 'Retry sign-out'
                  : 'Retry Connection'}
            </button>
            {sessionChanged && (
              <button type="button" className="button button-ghost" onClick={() => void logout()}>
                Sign out
              </button>
            )}
          </div>
        </div>
      </main>
    );
  }

  if (!initialized) {
    return (
      <>
        <Suspense fallback={null}>
          <SetupWizardView />
        </Suspense>
        <FeedbackHost />
      </>
    );
  }

  if (!authenticated) {
    return (
      <>
        <PinGateView />
        <FeedbackHost />
      </>
    );
  }

  const renderActiveView = () => {
    switch (activeNav) {
      case 'timeline':
        return <TimelineView />;
      case 'chat':
        return <ChatView />;
      case 'people':
        return <PeopleView onMergeModeChange={setPickingPeople} />;
      case 'albums':
        return <AlbumsView />;
      case 'favorites':
        return <FavoritesView />;
      case 'map':
        return <MapView />;
      case 'memories':
        return <MemoriesView />;
      case 'duplicates':
        return <DuplicatesView />;
      case 'trash':
        return <TrashView />;
      case 'settings':
        return <SettingsView />;
    }
  };

  const hasFileDrag = (e: React.DragEvent): boolean =>
    Array.from(e.dataTransfer?.types ?? []).includes('Files');

  return (
    <div
      key={profile}
      data-chat-open={hideWorkspaceHeader && lightboxAssetId === null ? '' : undefined}
      className={`app-window-frame studio-shell${macDesktop ? ' native-titlebar' : ''}${isTauri() && windowsCaption ? ' windows-caption' : ''}`}
      onDragEnter={(e) => {
        if (!canUpload || uploadModalOpen || !hasFileDrag(e)) return;
        dragDepthRef.current += 1;
        setWindowDragActive(true);
      }}
      onDragOver={(e) => {
        if (!canUpload || uploadModalOpen || !hasFileDrag(e)) return;
        e.preventDefault();
      }}
      onDragLeave={(e) => {
        if (!canUpload || uploadModalOpen || !hasFileDrag(e)) return;
        dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
        if (dragDepthRef.current === 0) {
          setWindowDragActive(false);
        }
      }}
      onDrop={(e) => {
        if (!canUpload || uploadModalOpen || !hasFileDrag(e)) return;
        e.preventDefault();
        dragDepthRef.current = 0;
        setWindowDragActive(false);
        const files = Array.from(e.dataTransfer.files ?? []);
        if (files.length > 0) {
          setDroppedFiles(files);
          setUploadModalOpen(true);
        }
      }}
    >
      <FeedbackHost floatingToasts={isMobileViewport || lightboxAssetId !== null} />
      <PhotoMenuHost />
      {isTauri() && (
        <ContextMenuHost
          appItems={photoAppItems}
          onError={(err, title) => notifyError(err, title)}
        />
      )}
      <Lightbox />
      <SlideshowHost />
      <UploadModal
        open={uploadModalOpen}
        initialFiles={droppedFiles}
        onFilesAccepted={releaseDroppedFiles}
        onClose={handleCloseUploadModal}
      />

      {windowDragActive && canUpload && (
        <div className="app-drop-overlay" aria-hidden="true">
          <UploadCloud size={42} strokeWidth={1.3} />
          <div style={{ fontSize: 16, fontWeight: 600 }}>Drop photos or videos to upload</div>
          <div className="view-subtitle" style={{ marginTop: 0 }}>
            Files stream directly into Managed Uploads
          </div>
        </div>
      )}

      <PhotoSidebar showStatusBanner={!isMobileViewport && lightboxAssetId === null} />

      <div className="workspace">
        {!hideWorkspaceHeader && (
          <header className="workspace-header" data-tauri-drag-region="deep">
            {showSearchOmnibar ? (
              <SearchOmnibar
                inputRef={searchInputRef}
                pickingPeople={pickingPeople && activeNav === 'people' && !searchActive}
              />
            ) : (
              <div className="workspace-header-title" data-tauri-drag-region>
                {NAV_TITLES[activeNav]}
              </div>
            )}

            <div className="workspace-controls">
              {user && (
                <div className="row header-secondary-control" style={{ gap: 6 }}>
                  <span className="workspace-label">{user.display_name}</span>
                  <Badge tone={user.role === 'admin' ? 'info' : 'muted'}>{user.role}</Badge>
                </div>
              )}

              {showUploadControl && (
                <button
                  type="button"
                  aria-label="Upload"
                  {...dialogTriggerProps}
                  className="button button-primary"
                  onClick={() => {
                    setDroppedFiles([]);
                    setUploadModalOpen(true);
                  }}
                >
                  <Upload size={14} />
                  <span className="header-btn-label">Upload</span>
                </button>
              )}

              <button
                type="button"
                className="button button-quiet header-secondary-control"
                onClick={() => void logout()}
              >
                <LogOut size={14} />
                <span>Sign Out</span>
              </button>

              <button
                type="button"
                className={`button details-toggle status-pill-btn ${inspectorOpen ? 'is-active' : ''}`}
                aria-pressed={inspectorOpen}
                aria-label="Server Status"
                title="Server Status & Activity"
                onClick={(event) => {
                  openerRef.current = event.currentTarget;
                  if (!inspectorOpen) {
                    selectAsset(null);
                  }
                  toggleInspector();
                }}
              >
                <span
                  className={`status-live-dot${wsConnected ? ' is-online' : ' is-offline'}${activeJobCount > 0 || aiBusy ? ' is-busy' : ''}`}
                  aria-hidden="true"
                />
                <span className="header-btn-label">
                  {activeJobCount > 0 ? 'Indexing…' : aiBusy ? 'Analyzing…' : 'Status'}
                </span>
              </button>
            </div>
            {winDesktop && <WindowsCaptionButtons />}
          </header>
        )}

        <div className="workspace-body">
          {/* Each view starts at the top before its own scroll restoration or focus effects. */}
          <main key={searchActive ? 'search' : activeNav} className="content-viewport">
            {searchActive ? (
              <div className="view-content is-full-bleed">
                <SearchResultsView />
              </div>
            ) : (
              <div
                className={
                  activeNav === 'settings'
                    ? 'settings-enter'
                    : activeNav === 'chat'
                      ? 'chat-enter'
                      : 'view-content is-full-bleed'
                }
              >
                <PageErrorBoundary key={activeNav}>
                  <Suspense fallback={<SkeletonList rows={6} />}>{renderActiveView()}</Suspense>
                </PageErrorBoundary>
              </div>
            )}
          </main>

          {inspectorOpen && (
            <div className="status-drawer-scrim" aria-hidden="true" onClick={closeInspector} />
          )}

          <div
            className={`status-drawer-slot${inspectorOpen ? ' is-open' : ''}`}
            inert={!inspectorOpen}
            aria-hidden={!inspectorOpen}
          >
            <InspectorDrawer
              open={inspectorOpen}
              closeRef={closeButtonRef}
              onClose={closeInspector}
            />
          </div>
        </div>
      </div>

      <MobileTabBar />
      <WhatsNewNotice appName="TruongPhoto" />
      <UpdateNotice
        appName="TruongPhoto"
        enabled={isTauri() && user?.role === 'admin'}
        hidden={activeNav === 'settings'}
        check={async () => (await checkNativeUpdater())?.version ?? null}
        onView={() => setActiveNav('settings', 'updates')}
      />
    </div>
  );
};

export default App;
