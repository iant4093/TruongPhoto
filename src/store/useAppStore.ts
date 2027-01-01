import { receiveLiveFavorites } from '../lib/favoriteEdits';
import { withConnectionDeadline } from '../lib/connection';
import { pageHidden } from '../lib/pageVisibility';
import { create } from 'zustand';
import {
  ApiClientError,
  WsClient,
  createChatSession,
  deleteChatSession,
  desktopBootstrap,
  getAdminSettings,
  getAiModelsDashboard,
  getAuthStatus,
  getChatSession,
  getMe,
  getSetupStatus,
  getSystemInfo,
  initializeSetup,
  listAdminUsers,
  listChatSessions,
  listFolders,
  loginWithProfilePin,
  logout as apiLogout,
  releaseChat,
  searchLibrary,
  sendChatMessage,
  stopChat,
  setUnauthorizedHandler,
  verifyServerPin,
  getSimilarAssets,
} from '../lib/api';
import { exportJobFinished } from '../lib/exportJobs';
import { applySettingsChange } from '../lib/systemInfo';
import { clearProfileMemory, profileGeneration } from '../lib/profileCache';
import { assignNewChatDraft, clearSentChatDraft, setChatDraft, useChatDrafts } from './chatDrafts';
import { clearCachedLayouts } from '../lib/layoutCache';
import { useSlideshow } from '../components/Slideshow';
import { getDesktopBootstrap, isTauri } from '../lib/tauri';
import { useFeedback } from './feedback';
import type {
  ActiveJobInfo,
  AdminUserView,
  AiModelsDashboardResponse,
  AppSettings,
  ChatMessageView,
  ChatSessionSummary,
  ChatSessionWithMessagesResponse,
  FolderView,
  MeResponse,
  NavTab,
  PowerState,
  ProfileSummary,
  RouterPlan,
  SearchRequest,
  SearchResponse,
  SendChatMessageResponse,
  SetupInitializeRequest,
  SetupStatusResponse,
  SystemInfoResponse,
  TailscaleStatus,
  ThrottleStatus,
  UserPublic,
  WsServerEvent,
} from '../types/api';

import { signOutInterrupted, shareSessionChange, watchSessionChanges } from '../lib/browserSession';

export interface LiveMetrics {
  uptime_secs: number;
  process_ram_bytes: number;
  process_cpu_percent: number;
  system_cpu_percent: number;
  db_size_bytes: number;
  active_jobs: number;
  updated_at_ms: number;
}

export type SettingsTarget = 'ai' | 'folders' | 'updates';

export interface AppState {
  activeNav: NavTab;
  settingsTarget: SettingsTarget | null;
  inspectorOpen: boolean;
  searchQuery: string;

  bootstrapping: boolean;
  signOutState: 'pending' | 'unconfirmed' | null;
  sessionChanged: boolean;
  bootstrapError: string | null;
  initialized: boolean;
  authenticated: boolean;
  serverGatePassed: boolean;
  desktopPinLock: boolean;
  profiles: ProfileSummary[] | null;
  setupStatus: SetupStatusResponse | null;

  user: UserPublic | null;
  allowedFolderIds: string[] | null;
  systemInfo: SystemInfoResponse | null;
  folders: FolderView[];
  adminUsers: AdminUserView[];
  adminSettings: AppSettings | null;

  wsConnected: boolean;
  liveMetrics: LiveMetrics | null;
  powerState: PowerState | null;
  throttleStatus: ThrottleStatus | null;
  tailscaleStatus: TailscaleStatus | null;

  // Phase 1 UI & library sync state
  selectedAssetId: string | null;
  lightboxAssetId: string | null;
  lightboxAssetIds: string[];
  lightboxInitialTimestampSec: number | null;
  uploadModalOpen: boolean;
  activeJobs: Record<number, ActiveJobInfo>;
  /** True while background AI analysis is processing photos (cleared 30 s after the last batch). */
  aiBusy: boolean;
  libraryRevision: number;
  /** Watched-folder changes or missed live updates, excluding local edits. */
  mediaRefresh: number;

  // Phase 2 Search & AI state
  searchActive: boolean;
  searchRequest: SearchRequest;
  searchResponse: SearchResponse | null;
  searchLoading: boolean;
  searchLoadingMore: boolean;
  searchError: string | null;
  searchPageFailure: 'retry' | 'expired' | null;
  /** Title shown while the search results are "photos similar to" an asset (not a text query). */
  searchSimilarTo: string | null;
  /** The photo whose similar photos are shown (so Retry can ask again). */
  searchSimilarAssetId: string | null;
  aiDashboard: AiModelsDashboardResponse | null;

  // Phase 3 Conversational Search state
  chatDrawerOpen: boolean;
  chatSessions: ChatSessionSummary[];
  olderSessionsBefore: ChatSessionSummary | null;
  releaseChatHistory: () => void;
  activeChatSessionId: string | null;
  chatMessages: ChatMessageView[];
  chatHasOlder: boolean;
  loadOlderMessages: () => Promise<void>;
  chatActiveFilters: RouterPlan | null;
  chatSending: boolean;
  chatOpeningId: string | null;
  chatPendingStartedAt: number | null;
  chatLastReranked: boolean;
  chatError: string | null;
  chatFailedPrompt: string | null;
  chatChoice: {
    key: string;
    people: import('../types/api').PersonSummary[];
    selected: Record<string, string>;
  } | null;

  setActiveNav: (nav: NavTab, target?: SettingsTarget) => void;
  toggleInspector: () => void;
  setInspectorOpen: (open: boolean) => void;
  setSearchQuery: (query: string) => void;

  selectAsset: (id: string | null) => void;
  openLightbox: (assetId: string, assetIds: string[], initialTimestampSec?: number | null) => void;
  closeLightbox: () => void;
  setLightboxAsset: (assetId: string) => void;
  removeLightboxAsset: (assetId: string) => void;
  setUploadModalOpen: (open: boolean) => void;
  bumpLibraryRevision: () => void;

  /** `keepInput`: a background refresh, which leaves the search box's text as typed. */
  runSearch: (partial?: Partial<SearchRequest>, opts?: { keepInput?: boolean }) => Promise<void>;
  loadMoreSearch: () => Promise<void>;
  setSearchFilters: (partial: Partial<SearchRequest>) => void;
  clearSearch: () => void;
  /** Shows photos that look like `assetId` in the search results view. */
  showSimilar: (assetId: string, label: string) => Promise<void>;
  refreshAiDashboard: () => Promise<void>;

  setChatDrawerOpen: (open: boolean) => void;
  toggleChatDrawer: () => void;
  loadChatSessions: (older?: boolean) => Promise<void>;
  createNewChatSession: (title?: string) => Promise<ChatSessionSummary>;
  selectChatSession: (sessionId: string | null) => Promise<void>;
  removeChatSession: (sessionId: string) => Promise<void>;
  sendChatPrompt: (
    content: string,
    limit?: number,
    choices?: Record<string, string>,
  ) => Promise<ChatReply>;
  abortChatPrompt: () => void;
  clearChatError: () => void;

  observeSession: () => () => void;
  bootstrap: () => Promise<void>;
  submitServerPin: (pin: string) => Promise<ProfileSummary[]>;
  submitProfileLogin: (
    userId: string,
    profilePin: string,
    serverPin?: string | null,
  ) => Promise<void>;
  completeSetup: (req: SetupInitializeRequest) => Promise<void>;
  logout: () => Promise<void>;

  refreshSystemInfo: () => Promise<void>;
  refreshFolders: () => Promise<void>;
  refreshAdminData: () => Promise<void>;

  connectWs: () => void;
  disconnectWs: () => void;
  applyWsEvent: (event: WsServerEvent) => void;
  handleUnauthorized: () => void;
  resetForTest: () => void;
}

const defaultSearchRequest = (): SearchRequest => ({
  mode: 'hybrid',
  limit: 60,
  offset: 0,
});

const initialDataState = {
  activeNav: 'timeline' as NavTab,
  settingsTarget: null as SettingsTarget | null,
  inspectorOpen: false,
  searchQuery: '',
  bootstrapping: true,
  signOutState: null,
  sessionChanged: false,
  bootstrapError: null as string | null,
  initialized: false,
  authenticated: false,
  serverGatePassed: false,
  desktopPinLock: false,
  profiles: null as ProfileSummary[] | null,
  setupStatus: null as SetupStatusResponse | null,
  user: null as UserPublic | null,
  allowedFolderIds: null as string[] | null,
  systemInfo: null as SystemInfoResponse | null,
  folders: [] as FolderView[],
  adminUsers: [] as AdminUserView[],
  adminSettings: null as AppSettings | null,
  wsConnected: false,
  liveMetrics: null as LiveMetrics | null,
  powerState: null as PowerState | null,
  throttleStatus: null as ThrottleStatus | null,
  tailscaleStatus: null as TailscaleStatus | null,
  selectedAssetId: null as string | null,
  lightboxAssetId: null as string | null,
  lightboxAssetIds: [] as string[],
  lightboxInitialTimestampSec: null as number | null,
  uploadModalOpen: false,
  activeJobs: {} as Record<number, ActiveJobInfo>,
  aiBusy: false,
  libraryRevision: 0,
  mediaRefresh: 0,
  searchActive: false,
  searchRequest: defaultSearchRequest(),
  searchResponse: null as SearchResponse | null,
  searchLoading: false,
  searchLoadingMore: false,
  searchError: null as string | null,
  searchPageFailure: null,
  searchSimilarTo: null as string | null,
  searchSimilarAssetId: null as string | null,
  aiDashboard: null as AiModelsDashboardResponse | null,
  chatDrawerOpen: false,
  chatSessions: [] as ChatSessionSummary[],
  olderSessionsBefore: null as ChatSessionSummary | null,
  activeChatSessionId: null as string | null,
  chatMessages: [] as ChatMessageView[],
  chatHasOlder: false,
  chatActiveFilters: null as RouterPlan | null,
  chatSending: false,
  chatOpeningId: null,
  chatPendingStartedAt: null as number | null,
  chatLastReranked: false,
  chatError: null as string | null,
  chatFailedPrompt: null as string | null,
  chatChoice: null,
};

let wsClient: WsClient | null = null;
/** Set when the live connection drops, so the next `connected` catches up on what was missed. */
let wsMissedEvents = false;
let folderChangedTimer: ReturnType<typeof setTimeout> | null = null;
/** When the open page last reloaded for folder changes. */
let folderChangedReloadAt = 0;
/** A burst is answered after this long... */
const FOLDER_CHANGED_DELAY_MS = 1500;
/**
 * ...and, while changes keep coming (a long scan or import), at most this often: reloading a
 * 70,000-photo timeline every second and a half made scrolling it stutter during scans.
 */
const FOLDER_CHANGED_MIN_INTERVAL_MS = 8000;
let pendingSearch: AbortController | null = null;

function cancelSearch() {
  pendingSearch?.abort();
  pendingSearch = null;
}

function beginSearch() {
  cancelSearch();
  pendingSearch = new AbortController();
  return pendingSearch;
}

let chatSeq = 0;
let chatListRequest: AbortController | null = null;
let chatPageRequest: AbortController | null = null;
let previewPendingReply = false;
let chatRequestId: string | null = null;
// A new conversation may still be waiting for its session ID on the
// first status poll. Read the request ID again on each active poll.
export const currentChatRequest = () => chatRequestId;
let chatAbortController: AbortController | null = null;
let desktopReloginInFlight = false;

/**
 * Whether `user` is the account the desktop app signs in as by itself: the server picks the
 * oldest active admin.
 */
function isDesktopAccount(user: UserPublic | null, adminUsers: AdminUserView[]): boolean {
  if (!user || user.role !== 'admin') return false;
  const primary = adminUsers
    .filter((u) => u.role === 'admin' && u.disabled_at_ms === null)
    .reduce<AdminUserView | null>(
      (best, u) =>
        !best ||
        u.created_at_ms < best.created_at_ms ||
        (u.created_at_ms === best.created_at_ms && u.id < best.id)
          ? u
          : best,
      null,
    );
  // No list loaded: an admin is the best guess.
  return primary === null || primary.id === user.id;
}

/** AI analysis counts as idle once no batch progress arrived for this long. */
const AI_BUSY_IDLE_MS = 30_000;

/** Minimum spacing between live count refreshes driven by scan / AI progress events. */
const LIVE_REFRESH_INTERVAL_MS = 4000;

/**
 * Leading + trailing throttle: runs `task` at most once per `intervalMs`, and always once more
 * after the last call so the final counts land even when progress events stop.
 */
function createThrottledTask(task: () => void, intervalMs: number) {
  let lastRunAt = 0;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const run = () => {
    timer = null;
    lastRunAt = Date.now();
    task();
  };
  return {
    schedule() {
      if (timer !== null) return;
      const wait = Math.max(0, lastRunAt + intervalMs - Date.now());
      timer = setTimeout(run, wait);
    },
    cancel() {
      if (timer !== null) clearTimeout(timer);
      timer = null;
    },
  };
}

// History carries the saved reply and its preview, without live search totals.
type ChatReply = Pick<
  SendChatMessageResponse,
  'user_message' | 'assistant_message' | 'active_filters' | 'hits' | 'reranked'
>;

function savedReply(
  page: ChatSessionWithMessagesResponse,
  after: string,
  content: string,
): ChatReply | null {
  const user = page.messages.at(-2);
  const answer = page.messages.at(-1);
  // Match exactly one new pair. The same words earlier in the thread or
  // a newer follow-up in a second window cannot acknowledge this send.
  const adjacent = after
    ? page.messages.at(-3)?.id === after
    : !page.has_older && page.messages.length === 2;
  if (
    !adjacent ||
    user?.role !== 'user' ||
    answer?.role !== 'assistant' ||
    user.session_id !== page.session.id ||
    answer.session_id !== page.session.id ||
    user.content !== content.trim()
  )
    return null;
  return {
    user_message: user,
    assistant_message: answer,
    hits: answer.hits,
    active_filters: page.session.active_filters,
    reranked: answer.reranked,
  };
}

function chatPreview(message: ChatMessageView): ChatMessageView {
  if (message.hits.length <= 8 && !message.remaining_hit_ids?.length) return message;
  return {
    ...message,
    hits: message.hits.slice(0, 8),
    remaining_hit_ids: undefined,
    has_more_hits: true,
  };
}

// Screens showing the AI queue numbers (status drawer, Settings AI panel). The queue is only
// re-fetched on progress events while one of them is on screen and the window is visible.
let aiDashboardWatchers = 0;

/** Keeps the AI queue numbers live while the caller is mounted; returns the cleanup. */
export function watchAiDashboard(): () => void {
  aiDashboardWatchers += 1;
  let active = true;
  return () => {
    if (!active) return;
    active = false;
    aiDashboardWatchers = Math.max(0, aiDashboardWatchers - 1);
  };
}

function cancelChatHistory(): void {
  chatListRequest?.abort();
  chatListRequest = null;
  chatPageRequest?.abort();
  chatPageRequest = null;
}

async function readChatPage(id: string, offset = 0, beforeMessageId?: string) {
  chatPageRequest?.abort();
  const request = new AbortController();
  chatPageRequest = request;
  try {
    const page = await getChatSession(id, offset, request.signal, beforeMessageId);
    if (!request.signal.aborted) return page;
  } catch (err) {
    if (!request.signal.aborted) throw err;
  } finally {
    if (chatPageRequest === request) chatPageRequest = null;
  }
}

function abortActiveChatRequest(): void {
  if (chatAbortController) {
    if (chatRequestId) void stopChat(chatRequestId).catch(() => {});
    chatRequestId = null;
    chatAbortController.abort();
    chatAbortController = null;
  }
}

const signedOutState = () => ({
  signOutState: null,
  sessionChanged: false,
  authenticated: false,
  serverGatePassed: false,
  bootstrapError: null as string | null,
  profiles: null as ProfileSummary[] | null,
  user: null as UserPublic | null,
  allowedFolderIds: null as string[] | null,
  systemInfo: null as SystemInfoResponse | null,
  folders: [] as FolderView[],
  adminUsers: [] as AdminUserView[],
  adminSettings: null as AppSettings | null,
  wsConnected: false,
  liveMetrics: null as LiveMetrics | null,
  powerState: null as PowerState | null,
  throttleStatus: null as ThrottleStatus | null,
  tailscaleStatus: null as TailscaleStatus | null,
  inspectorOpen: false,
  activeNav: 'timeline' as NavTab,
  settingsTarget: null as SettingsTarget | null,
  searchQuery: '',
  selectedAssetId: null as string | null,
  lightboxAssetId: null as string | null,
  lightboxAssetIds: [] as string[],
  lightboxInitialTimestampSec: null as number | null,
  uploadModalOpen: false,
  activeJobs: {} as Record<number, ActiveJobInfo>,
  aiBusy: false,
  libraryRevision: 0,
  mediaRefresh: 0,
  searchActive: false,
  searchRequest: defaultSearchRequest(),
  searchResponse: null as SearchResponse | null,
  searchLoading: false,
  searchLoadingMore: false,
  searchError: null as string | null,
  searchPageFailure: null,
  searchSimilarTo: null as string | null,
  searchSimilarAssetId: null as string | null,
  aiDashboard: null as AiModelsDashboardResponse | null,
  chatDrawerOpen: false,
  chatSessions: [] as ChatSessionSummary[],
  olderSessionsBefore: null as ChatSessionSummary | null,
  activeChatSessionId: null as string | null,
  chatMessages: [] as ChatMessageView[],
  chatHasOlder: false,
  chatActiveFilters: null as RouterPlan | null,
  chatSending: false,
  chatOpeningId: null,
  chatPendingStartedAt: null as number | null,
  chatLastReranked: false,
  chatError: null as string | null,
  chatFailedPrompt: null as string | null,
  chatChoice: null,
});

export function errorMessage(err: unknown): string {
  if (err instanceof ApiClientError) return err.message;
  // fetch() failing outright ("Failed to fetch" / Safari's "Load failed") means no connection.
  if (err instanceof TypeError && /fetch|load failed|network/i.test(err.message)) {
    return "Can't reach TruongPhoto. Check the connection and try again.";
  }
  if (err instanceof Error) return err.message;
  return String(err);
}

export function selectJobLabel({ activeJobs }: AppState) {
  const keys = Object.keys(activeJobs);
  if (!keys.length) return null;
  return keys.some((id) => activeJobs[Number(id)].kind === 'export') ? 'Exporting…' : 'Indexing…';
}

// Remember only the intent to sign out in this window. A reload during an
// interrupted request should not silently reopen the previous profile.
export const useAppStore = create<AppState>((set, get) => {
  // Keep the sidebar photo count, watched-folder counts and the AI queue live while a scan or AI
  // analysis is running, without re-fetching on every progress tick.
  const liveLibraryCounts = createThrottledTask(() => {
    if (!get().authenticated) return;
    void get()
      .refreshSystemInfo()
      .catch(() => {});
    void get()
      .refreshFolders()
      .catch(() => {});
  }, LIVE_REFRESH_INTERVAL_MS);
  let aiBusyTimer: ReturnType<typeof setTimeout> | null = null;
  const markAiBusy = () => {
    if (!get().aiBusy) set({ aiBusy: true });
    if (aiBusyTimer !== null) clearTimeout(aiBusyTimer);
    aiBusyTimer = setTimeout(() => {
      aiBusyTimer = null;
      set({ aiBusy: false });
    }, AI_BUSY_IDLE_MS);
  };
  const clearAiBusy = () => {
    if (aiBusyTimer !== null) clearTimeout(aiBusyTimer);
    aiBusyTimer = null;
  };
  const liveAiQueue = createThrottledTask(() => {
    if (!get().authenticated || get().user?.role !== 'admin') return;
    if (aiDashboardWatchers === 0) return;
    if (pageHidden()) return;
    void get()
      .refreshAiDashboard()
      .catch(() => {});
  }, LIVE_REFRESH_INTERVAL_MS);

  // One teardown path for explicit sign-out, an expired session, a profile
  // switch or changed access. Stop any active reply before retiring its session.
  let checkingAccess: AbortController | null = null;
  let lastHandshakeCheck = -Infinity;
  const leaveProfile = () => {
    checkingAccess?.abort();
    checkingAccess = null;
    lastHandshakeCheck = -Infinity;
    clearAiBusy();
    liveLibraryCounts.cancel();
    liveAiQueue.cancel();
    abortActiveChatRequest();
    get().disconnectWs();
    cancelChatHistory();
    clearProfileMemory();
    void clearCachedLayouts();
    useSlideshow.getState().stop();
    useFeedback.getState().clearAll();
    cancelSearch();
    chatSeq++;
  };

  const scopeChanged = (me: MeResponse) => {
    const previous = get();
    return (
      previous.user &&
      (previous.user.id !== me.user.id ||
        previous.user.role !== me.user.role ||
        JSON.stringify(previous.allowedFolderIds) !== JSON.stringify(me.allowed_folder_ids))
    );
  };

  const loadAuthenticatedSession = async (signal: AbortSignal): Promise<void> => {
    const [me, sysInfo, folders] = await Promise.all([
      getMe(signal),
      getSystemInfo(signal),
      listFolders(signal),
    ]);

    let adminUsers: AdminUserView[] = [];
    let adminSettings: AppSettings | null = null;
    if (me.user.role === 'admin') {
      [adminUsers, adminSettings] = await Promise.all([
        listAdminUsers(signal),
        getAdminSettings(signal),
      ]);
    }

    if (scopeChanged(me)) {
      leaveProfile();
      set(signedOutState());
    }
    set({
      initialized: true,
      authenticated: true,
      serverGatePassed: true,
      profiles: null,
      setupStatus: null,
      desktopPinLock: sysInfo.desktop_pin_lock,
      user: me.user,
      allowedFolderIds: me.allowed_folder_ids,
      systemInfo: sysInfo,
      powerState: sysInfo.power,
      throttleStatus: sysInfo.throttle ?? null,
      folders,
      adminUsers,
      adminSettings,
      bootstrapError: null,
    });

    get().connectWs();
  };

  let startup: { controller: AbortController; pending: Promise<void> } | null = null;
  const cancelStartup = () => {
    startup?.controller.abort();
    startup = null;
  };
  const retireSession = (reason: 'signing-out' | 'signed-in' | 'signed-out' | 'access') => {
    cancelStartup();
    leaveProfile();
    set({
      ...signedOutState(),
      initialized: true,
      bootstrapping: false,
      signOutState: reason === 'signing-out' ? 'unconfirmed' : null,
      sessionChanged: reason === 'signed-in' || reason === 'access',
    });
  };

  // A suspended device can miss the session close entirely. Browsers do
  // not expose an HTTP status for failed WebSocket handshakes. Confirm
  // access via /me, coalescing failures while the server is unreachable.
  const checkAccess = (failedHandshake: boolean) => {
    if (!get().authenticated || checkingAccess) return;
    if (failedHandshake) {
      const now = performance.now();
      if (navigator.onLine === false || now - lastHandshakeCheck < 15_000) return;
      lastHandshakeCheck = now;
    }
    const controller = new AbortController();
    checkingAccess = controller;
    void withConnectionDeadline(getMe, controller)
      .then((me) => {
        if (checkingAccess === controller && scopeChanged(me)) retireSession('access');
      })
      .catch(() => {
        // A 401 goes through handleUnauthorized. An offline server can recover.
      })
      .finally(() => {
        if (checkingAccess === controller) checkingAccess = null;
      });
  };
  const openLibrary = async (signal: AbortSignal) => {
    const status = await getAuthStatus(signal);
    if ((!status.initialized || !status.authenticated) && get().user) {
      leaveProfile();
      set(signedOutState());
    }
    if (!status.initialized) {
      const setupStatus = await getSetupStatus(signal);
      set({
        initialized: false,
        authenticated: false,
        serverGatePassed: false,
        desktopPinLock: status.desktop_pin_lock,
        profiles: null,
        user: null,
        allowedFolderIds: null,
        setupStatus,
      });
      return;
    }

    if (!status.authenticated) {
      if (isTauri() && !status.desktop_pin_lock) {
        try {
          const info = await getDesktopBootstrap();
          // A native call can finish even after a timeout or sign-out.
          if (signal.aborted) return;
          await desktopBootstrap(info.desktop_bootstrap_token, signal);
          return loadAuthenticatedSession(signal);
        } catch (err) {
          // A locked desktop can still use the PIN screen. Leave network
          // failures retryable instead of asking for an unrelated PIN.
          if (!(err instanceof ApiClientError && [401, 403].includes(err.status))) throw err;
        }
      }

      set({
        initialized: true,
        authenticated: false,
        serverGatePassed: status.server_gate_passed,
        desktopPinLock: status.desktop_pin_lock,
        profiles: status.profiles,
        user: null,
        allowedFolderIds: null,
        setupStatus: null,
      });
      return;
    }

    await loadAuthenticatedSession(signal);
  };

  return {
    ...initialDataState,

    setActiveNav: (nav, target) =>
      set((s) => {
        const shouldClearSearch = s.searchActive || s.searchQuery.length > 0;
        if (shouldClearSearch) {
          cancelSearch();
        }
        return {
          activeNav: nav,
          settingsTarget: nav === 'settings' ? (target ?? null) : null,
          selectedAssetId: null,
          ...(nav === 'chat' ? { chatDrawerOpen: false } : {}),
          ...(shouldClearSearch
            ? {
                searchActive: false,
                searchSimilarTo: null,
                searchSimilarAssetId: null,
                searchPageFailure: null,
                searchQuery: '',
                searchRequest: defaultSearchRequest(),
                searchResponse: null,
                searchLoading: false,
                searchLoadingMore: false,
                searchError: null,
              }
            : {}),
        };
      }),
    toggleInspector: () =>
      set((s) => ({
        inspectorOpen: !s.inspectorOpen,
        ...(!s.inspectorOpen ? { chatDrawerOpen: false } : {}),
      })),
    setInspectorOpen: (open) =>
      set((s) => ({
        inspectorOpen: open,
        ...(open ? { chatDrawerOpen: false } : { chatDrawerOpen: s.chatDrawerOpen }),
      })),
    setSearchQuery: (query) => set({ searchQuery: query }),

    selectAsset: (id) => set({ selectedAssetId: id }),
    openLightbox: (assetId, assetIds, initialTimestampSec = null) =>
      set({
        lightboxAssetId: assetId,
        lightboxAssetIds: assetIds,
        lightboxInitialTimestampSec: initialTimestampSec ?? null,
        selectedAssetId: assetId,
      }),
    closeLightbox: () =>
      set({
        lightboxAssetId: null,
        lightboxAssetIds: [],
        lightboxInitialTimestampSec: null,
        selectedAssetId: null,
      }),
    setLightboxAsset: (assetId) =>
      set({
        lightboxAssetId: assetId,
        lightboxInitialTimestampSec: null,
        selectedAssetId: assetId,
      }),
    removeLightboxAsset: (assetId) =>
      set((state) => {
        const idx = state.lightboxAssetIds.indexOf(assetId);
        // Trash can finish after the user has advanced, closed the viewer or opened
        // another list. Remove a stale entry without stealing the current position.
        if (idx < 0 && state.lightboxAssetId !== assetId) return state;
        const nextIds = state.lightboxAssetIds.filter((id) => id !== assetId);
        if (state.lightboxAssetId !== assetId) return { lightboxAssetIds: nextIds };
        if (nextIds.length === 0) {
          return {
            lightboxAssetId: null,
            lightboxAssetIds: [],
            lightboxInitialTimestampSec: null,
            selectedAssetId: null,
          };
        }
        const nextIdx = idx < 0 ? 0 : Math.min(idx, nextIds.length - 1);
        const nextId = nextIds[nextIdx];
        return {
          lightboxAssetId: nextId,
          lightboxAssetIds: nextIds,
          lightboxInitialTimestampSec: null,
          selectedAssetId: nextId,
        };
      }),
    setUploadModalOpen: (open) => set({ uploadModalOpen: open }),
    bumpLibraryRevision: () => set((s) => ({ libraryRevision: s.libraryRevision + 1 })),

    runSearch: async (partial, opts) => {
      const prev = get().searchRequest;
      const merged: SearchRequest = {
        ...prev,
        ...partial,
        offset: partial?.offset ?? 0,
      };
      delete merged.cursor;
      if (merged.query === undefined) {
        const trimmed = get().searchQuery.trim();
        if (trimmed) {
          merged.query = trimmed;
        }
      }
      const nextQuery = merged.query ?? '';
      const request = beginSearch();
      set({
        searchPageFailure: null,
        searchSimilarTo: null,
        searchSimilarAssetId: null,
        searchActive: true,
        searchLoading: true,
        searchLoadingMore: false,
        searchError: null,
        searchRequest: merged,
        ...(opts?.keepInput ? {} : { searchQuery: nextQuery }),
      });

      try {
        const res = await searchLibrary(merged, request.signal);
        if (!request.signal.aborted) {
          set({ searchResponse: res, searchLoading: false, searchError: null });
        }
      } catch (err) {
        if (request.signal.aborted) return;
        // A background refresh should not erase a loaded page if the server goes offline.
        const retained =
          opts?.keepInput && (prev.query ?? '') === (merged.query ?? '')
            ? get().searchResponse
            : null;
        set({
          searchResponse: retained,
          searchPageFailure: retained ? 'expired' : null,
          searchLoading: false,
          searchError: errorMessage(err),
        });
        throw err;
      } finally {
        if (pendingSearch === request) pendingSearch = null;
      }
    },

    loadMoreSearch: async () => {
      const state = get();
      if (
        state.searchLoading ||
        state.searchLoadingMore ||
        !state.searchResponse ||
        state.searchPageFailure === 'expired'
      )
        return;
      const loadedCount = state.searchResponse.items.length;
      const cursor = state.searchResponse.next_cursor;
      if (
        cursor === null ||
        (cursor === undefined && loadedCount >= state.searchResponse.total_count)
      )
        return;
      const request = beginSearch();
      const nextReq: SearchRequest = {
        ...state.searchRequest,
        offset: loadedCount,
        ...(cursor ? { cursor } : {}),
      };
      set({ searchLoadingMore: true, searchError: null, searchPageFailure: null });
      try {
        const res = await searchLibrary(nextReq, request.signal);
        if (!request.signal.aborted) {
          set((cur) => {
            const existing = cur.searchResponse?.items ?? [];
            const seen = new Set(existing.map((h) => h.asset.id));
            const extra = res.items.filter((h) => !seen.has(h.asset.id) && !!seen.add(h.asset.id));
            const stalled =
              extra.length === 0 &&
              (!res.next_cursor || JSON.stringify(res.next_cursor) === JSON.stringify(cursor));
            return {
              searchResponse: {
                ...res,
                items: [...existing, ...extra],
                total_count: stalled
                  ? existing.length
                  : Math.max(res.total_count, existing.length + extra.length),
                next_cursor: stalled ? null : res.next_cursor,
              },
              searchLoadingMore: false,
            };
          });
        }
      } catch (err) {
        if (request.signal.aborted) return;
        set({
          searchLoadingMore: false,
          searchError: errorMessage(err),
          searchPageFailure:
            err instanceof ApiClientError && err.status === 409 ? 'expired' : 'retry',
        });
        throw err;
      } finally {
        if (pendingSearch === request) pendingSearch = null;
      }
    },

    setSearchFilters: (partial) =>
      set((state) => ({
        searchRequest: {
          ...state.searchRequest,
          ...partial,
        },
        ...(partial && 'query' in partial ? { searchQuery: partial.query ?? '' } : {}),
      })),

    showSimilar: async (assetId, label) => {
      const request = beginSearch();
      set({
        searchPageFailure: null,
        lightboxAssetId: null,
        lightboxAssetIds: [],
        searchActive: true,
        searchSimilarTo: label,
        searchSimilarAssetId: assetId,
        searchQuery: '',
        searchLoading: true,
        searchLoadingMore: false,
        searchError: null,
        searchResponse: null,
      });
      try {
        const res = await getSimilarAssets(assetId, undefined, request.signal);
        if (!request.signal.aborted) set({ searchResponse: res, searchLoading: false });
      } catch (err) {
        if (!request.signal.aborted) set({ searchError: errorMessage(err), searchLoading: false });
      } finally {
        if (pendingSearch === request) pendingSearch = null;
      }
    },

    clearSearch: () => {
      cancelSearch();
      set({
        searchPageFailure: null,
        searchSimilarTo: null,
        searchSimilarAssetId: null,
        searchActive: false,
        searchQuery: '',
        searchRequest: defaultSearchRequest(),
        searchResponse: null,
        searchLoading: false,
        searchLoadingMore: false,
        searchError: null,
      });
    },

    refreshAiDashboard: async () => {
      const aiDashboard = await getAiModelsDashboard();
      set({ aiDashboard });
    },

    setChatDrawerOpen: (open) =>
      set((s) => ({
        chatDrawerOpen: open,
        ...(open ? { inspectorOpen: false } : { inspectorOpen: s.inspectorOpen }),
      })),
    toggleChatDrawer: () =>
      set((s) => ({
        chatDrawerOpen: !s.chatDrawerOpen,
        ...(!s.chatDrawerOpen ? { inspectorOpen: false } : {}),
      })),

    loadChatSessions: async (older = false) => {
      const before = new Set(get().chatSessions);
      const cursor = older ? get().olderSessionsBefore : null;
      if (older && !cursor) return;
      chatListRequest?.abort();
      const request = new AbortController();
      chatListRequest = request;
      try {
        const page = await listChatSessions(cursor, request.signal);
        if (request.signal.aborted || (older && cursor !== get().olderSessionsBefore)) return;
        // A first question can create a thread while the initial list is in flight.
        // Keep new or updated items ahead of the older server snapshot.
        const current = get();
        const sessions = older
          ? [...current.chatSessions]
          : current.chatSessions.filter((item) => !before.has(item));
        const known = new Set(sessions.map((item) => item.id));
        for (const item of page.items) if (!known.has(item.id)) sessions.push(item);
        const active = current.chatSessions.find((item) => item.id === current.activeChatSessionId);
        if (!older && active && page.has_older && !sessions.some((item) => item.id === active.id))
          sessions.unshift(active);
        set({
          chatSessions: sessions,
          olderSessionsBefore: page.has_older ? (page.items.at(-1) ?? null) : null,
        });
      } catch (err) {
        if (!request.signal.aborted) throw err;
      } finally {
        if (chatListRequest === request) chatListRequest = null;
      }
    },

    releaseChatHistory: () =>
      set((state) => {
        cancelChatHistory();
        // A reply may still finish in the background after this trim.
        previewPendingReply = state.chatSending;
        const keep = state.chatSending ? 21 : 20;
        const sessions = state.chatSessions.slice(0, 50);
        const last = sessions.at(-1);
        const active = state.chatSessions.find((s) => s.id === state.activeChatSessionId);
        if (active && !sessions.includes(active)) sessions.unshift(active);
        return {
          chatOpeningId: null,
          chatSessions: sessions,
          olderSessionsBefore:
            state.chatSessions.length > 50 ? (last ?? null) : state.olderSessionsBefore,
          chatMessages: state.chatMessages.slice(-keep).map(chatPreview),
          chatHasOlder: state.chatHasOlder || state.chatMessages.length > keep,
        };
      }),

    createNewChatSession: async (title) => {
      chatPageRequest?.abort();
      abortActiveChatRequest();
      const seq = ++chatSeq;
      set({
        chatOpeningId: null,
        chatSending: false,
        chatPendingStartedAt: null,
        chatError: null,
        chatFailedPrompt: null,
        chatChoice: null,
      });
      const session = await createChatSession(title);
      if (seq === chatSeq) {
        set((state) => ({
          chatSessions: [session, ...state.chatSessions.filter((s) => s.id !== session.id)],
          activeChatSessionId: session.id,
          chatHasOlder: false,
          chatMessages: [],
          chatActiveFilters: null,
          chatLastReranked: false,
          chatSending: false,
          chatPendingStartedAt: null,
          chatError: null,
          chatFailedPrompt: null,
          chatChoice: null,
        }));
      }
      return session;
    },

    selectChatSession: async (sessionId) => {
      abortActiveChatRequest();
      chatPageRequest?.abort();
      const seq = ++chatSeq;
      set({
        chatOpeningId: sessionId,
        chatSending: false,
        chatPendingStartedAt: null,
        chatError: null,
        chatFailedPrompt: null,
        chatChoice: null,
      });
      if (sessionId === null) {
        // Save a new conversation only when its first prompt supplies a title.
        set({
          activeChatSessionId: null,
          chatMessages: [],
          chatHasOlder: false,
          chatActiveFilters: null,
          chatLastReranked: false,
        });
        return;
      }
      try {
        const detail = await readChatPage(sessionId);
        if (!detail || seq !== chatSeq || get().chatOpeningId !== sessionId) return;
        const lastAssistant = [...detail.messages].reverse().find((m) => m.role === 'assistant');
        set({
          activeChatSessionId: detail.session.id,
          chatOpeningId: null,
          chatMessages: detail.messages,
          chatHasOlder: !!detail.has_older,
          chatActiveFilters: detail.session.active_filters,
          chatLastReranked: Boolean(lastAssistant?.reranked),
        });
      } finally {
        if (seq === chatSeq && get().chatOpeningId === sessionId) set({ chatOpeningId: null });
      }
    },

    loadOlderMessages: async () => {
      const { activeChatSessionId: id, chatMessages, chatSending, chatHasOlder } = get();
      if (!id || chatSending || !chatHasOlder || get().chatOpeningId) return;
      const seq = chatSeq;
      const page = await readChatPage(id, chatMessages.length, chatMessages[0]?.id);
      if (!page || seq !== chatSeq || get().chatMessages !== chatMessages) return;
      const seen = new Set(chatMessages.map((m) => m.id));
      set({
        chatMessages: [...page.messages.filter((m) => !seen.has(m.id)), ...chatMessages],
        chatHasOlder: !!page.has_older,
      });
    },

    removeChatSession: async (sessionId) => {
      const generation = profileGeneration();
      if (get().activeChatSessionId === sessionId && get().chatSending) {
        get().abortChatPrompt();
      }
      await deleteChatSession(sessionId);
      if (generation !== profileGeneration()) return;
      setChatDraft(sessionId, '');
      chatListRequest?.abort();
      // A thumbnail click in another panel may have started opening the
      // thread while deletion was in flight. Never restore it from a late GET.
      if (get().chatOpeningId === sessionId) {
        chatPageRequest?.abort();
        set({ chatOpeningId: null });
      }
      if (get().activeChatSessionId === sessionId) {
        if (get().chatSending) get().abortChatPrompt();
        if (!get().chatOpeningId) chatPageRequest?.abort();
      }
      set((state) => {
        const remaining = state.chatSessions.filter((s) => s.id !== sessionId);
        const isActive = state.activeChatSessionId === sessionId;
        return {
          chatSessions: remaining,
          ...(isActive
            ? {
                activeChatSessionId: null,
                chatHasOlder: false,
                chatMessages: [],
                chatActiveFilters: null,
                chatLastReranked: false,
                chatSending: false,
                chatPendingStartedAt: null,
                chatError: null,
                chatFailedPrompt: null,
                chatChoice: null,
              }
            : {}),
        };
      });
    },

    abortChatPrompt: () => {
      abortActiveChatRequest();
      chatSeq += 1;
      set((state) => ({
        chatMessages: state.chatMessages.filter((m) => !m.id.startsWith('optimistic-user-')),
        chatSending: false,
        chatPendingStartedAt: null,
        chatError: null,
        chatFailedPrompt: null,
        chatChoice: null,
      }));
    },

    clearChatError: () => set({ chatError: null, chatFailedPrompt: null, chatChoice: null }),

    sendChatPrompt: async (content, limit, choices) => {
      if (get().chatOpeningId) throw new Error('Wait for the conversation to open');
      chatPageRequest?.abort();
      previewPendingReply = false;
      abortActiveChatRequest();
      const controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
      chatAbortController = controller;
      const seq = ++chatSeq;
      const nowMs = Date.now();
      const confirmed = get().chatMessages.filter((m) => !m.id.startsWith('optimistic-user-'));
      const after = get().activeChatSessionId ? (confirmed.at(-1)?.id ?? '') : '';
      const retrying = get().chatFailedPrompt === content && !get().chatChoice;
      let changed = false;
      const optimisticId = `optimistic-user-${nowMs}`;
      const optimisticUserMsg: ChatMessageView = {
        id: optimisticId,
        session_id: get().activeChatSessionId ?? 'pending',
        role: 'user',
        content,
        plan: null,
        hits: [],
        reranked: false,
        planner_mode: null,
        elapsed_ms: null,
        created_at_ms: nowMs,
      };

      set({
        chatSending: true,
        chatPendingStartedAt: nowMs,
        chatError: null,
        chatFailedPrompt: null,
        chatChoice: null,
        chatMessages: [...confirmed, optimisticUserMsg],
      });

      try {
        let sessionId = get().activeChatSessionId;
        if (!sessionId) {
          // Keep non-BMP characters intact at the title boundary. A lone
          // surrogate cannot be decoded as a Rust String on the server.
          const derivedTitle = Array.from(content.trim()).slice(0, 48).join('') || undefined;
          const created = await createChatSession(derivedTitle, controller?.signal);
          if (seq !== chatSeq) {
            throw new Error('Chat session reset while sending message');
          }
          sessionId = created.id;
          assignNewChatDraft(sessionId);
          set((state) => ({
            chatSessions: [created, ...state.chatSessions.filter((s) => s.id !== created.id)],
            activeChatSessionId: created.id,
            chatMessages: state.chatMessages.map((m) =>
              m.id === optimisticId ? { ...m, session_id: created.id } : m,
            ),
            chatActiveFilters: null,
            chatLastReranked: false,
          }));
        }

        chatRequestId = globalThis.crypto?.randomUUID?.() ?? `${nowMs}-${Math.random()}`;
        const res = await sendChatMessage(
          sessionId,
          content,
          limit,
          controller?.signal,
          chatRequestId,
          choices,
          after,
        ).catch(async (error: unknown): Promise<ChatReply> => {
          // A lost POST response does not mean the server rolled it back.
          // Check one bounded history page. Never replay a write automatically.
          const stale =
            error instanceof ApiClientError &&
            error.status === 409 &&
            (error.details as { refresh_conversation?: boolean } | null)?.refresh_conversation;
          const uncertain =
            error instanceof TypeError ||
            error instanceof SyntaxError ||
            (error instanceof ApiClientError && error.status >= 500);
          if ((!stale && !uncertain) || controller?.signal.aborted || seq !== chatSeq) throw error;
          const page = await getChatSession(sessionId, 0, controller?.signal).catch(() => null);
          if (
            !page ||
            page.session.id !== sessionId ||
            controller?.signal.aborted ||
            seq !== chatSeq ||
            get().activeChatSessionId !== sessionId
          )
            throw error;
          const last = page.messages.at(-1);
          if ((last?.id ?? '') === after) throw error;
          const saved = (!stale || retrying) && savedReply(page, after, content);
          if (saved) return saved;

          changed = true;
          if (!useChatDrafts.getState().drafts.has(sessionId)) setChatDraft(sessionId, content);
          set({
            chatMessages: page.messages,
            chatHasOlder: !!page.has_older,
            chatActiveFilters: page.session.active_filters,
            chatLastReranked: !!last?.reranked,
          });
          throw new Error(
            'This conversation changed. Check the latest reply before sending again.',
          );
        });
        if (chatAbortController === controller) {
          chatRequestId = null;
          chatAbortController = null;
        }
        if (seq === chatSeq) {
          clearSentChatDraft(sessionId, content);
          // Preserve stable React key from optimistic user bubble so it never remounts/re-animates on reply.
          const confirmedUserMsg = Object.assign({}, res.user_message, {
            _clientKey: optimisticId,
          }) as ChatMessageView;
          const keep = previewPendingReply ? 20 : 40;
          set((state) => ({
            chatMessages: [
              ...state.chatMessages
                .filter((m) => m.id !== optimisticId)
                .slice(-(keep - 2))
                .map(chatPreview),
              confirmedUserMsg,
              previewPendingReply ? chatPreview(res.assistant_message) : res.assistant_message,
            ],
            chatHasOlder: state.chatHasOlder || state.chatMessages.length + 1 > keep,
            chatActiveFilters: res.active_filters,
            chatLastReranked: res.reranked,
            chatSending: false,
            chatPendingStartedAt: null,
            chatError: null,
            chatFailedPrompt: null,
            chatChoice: null,
            chatSessions: state.chatSessions
              .map((s) =>
                s.id === sessionId
                  ? { ...s, updated_at_ms: res.assistant_message.created_at_ms }
                  : s,
              )
              .sort((a, b) => b.updated_at_ms - a.updated_at_ms),
          }));
        }
        return res;
      } catch (err) {
        if (chatAbortController === controller) {
          chatRequestId = null;
          chatAbortController = null;
        }
        const aborted =
          (err instanceof DOMException && err.name === 'AbortError') ||
          (err instanceof Error && err.name === 'AbortError');
        if (seq === chatSeq) {
          const details =
            err instanceof ApiClientError
              ? (err.details as {
                  choose_person?: string;
                  people?: import('../types/api').PersonSummary[];
                } | null)
              : null;
          set((state) => ({
            chatChoice:
              !aborted && details?.choose_person && details.people?.length
                ? { key: details.choose_person, people: details.people, selected: choices ?? {} }
                : null,
            chatMessages: state.chatMessages.filter((m) => m.id !== optimisticId),
            chatSending: false,
            chatPendingStartedAt: null,
            chatError: aborted ? null : errorMessage(err),
            chatFailedPrompt: aborted || changed ? null : content,
          }));
        }
        throw err;
      }
    },

    observeSession: () =>
      watchSessionChanges((notice) => {
        // A different tab can replace the cookie while this tab is loading,
        // streaming or asleep. Never open another profile automatically.
        if (notice === 'signing-out' && get().signOutState === 'pending') return;
        retireSession(notice);
      }),

    bootstrap: () => {
      if (get().signOutState === 'pending') return Promise.resolve();
      if (startup) return startup.pending;
      setUnauthorizedHandler(() => get().handleUnauthorized());
      if (signOutInterrupted()) {
        set({
          ...signedOutState(),
          initialized: true,
          bootstrapping: false,
          signOutState: 'unconfirmed',
        });
        return Promise.resolve();
      }
      const controller = new AbortController();
      const pending = withConnectionDeadline(openLibrary, controller)
        .catch((err) => {
          if (startup?.controller === controller) set({ bootstrapError: errorMessage(err) });
        })
        .finally(() => {
          if (startup?.controller !== controller) return;
          startup = null;
          set({ bootstrapping: false });
        });
      startup = { controller, pending };
      set({ bootstrapping: true, bootstrapError: null, sessionChanged: false });
      return pending;
    },

    submitServerPin: (pin) =>
      withConnectionDeadline(async (signal) => {
        const res = await verifyServerPin(pin, signal);
        set({ serverGatePassed: true, profiles: res.profiles });
        return res.profiles;
      }),

    submitProfileLogin: (userId, profilePin, serverPin = null) =>
      withConnectionDeadline(async (signal) => {
        await loginWithProfilePin(
          {
            user_id: userId,
            profile_pin: profilePin,
            server_pin: serverPin,
          },
          signal,
        );
        shareSessionChange('signed-in');
        await loadAuthenticatedSession(signal);
      }),

    completeSetup: async (req) => {
      try {
        await initializeSetup(req);
      } catch (err) {
        // An earlier attempt already finished setup (only loading the session afterwards
        // failed): carry on with the normal start instead of a dead end.
        if (err instanceof ApiClientError && err.code === 'ALREADY_INITIALIZED') {
          await get().bootstrap();
          return;
        }
        throw err;
      }
      shareSessionChange('signed-in');
      await withConnectionDeadline(loadAuthenticatedSession);
    },

    logout: async () => {
      if (get().signOutState === 'pending') return;
      cancelStartup();
      shareSessionChange('signing-out');
      if (get().authenticated && (get().activeNav === 'chat' || get().chatSending)) {
        void releaseChat().catch(() => {});
      }
      leaveProfile();
      const generation = profileGeneration();
      set({ ...signedOutState(), bootstrapping: false, signOutState: 'pending' });
      const controller = new AbortController();
      const timeout = setTimeout(() => controller.abort(), 12_000);
      try {
        await apiLogout(controller.signal);
      } catch (error) {
        // An expired session is already signed out. If the request could not
        // be confirmed, leave the library hidden and offer an explicit retry.
        if (!(error instanceof ApiClientError && error.status === 401)) {
          if (generation === profileGeneration()) set({ signOutState: 'unconfirmed' });
          return;
        }
      } finally {
        clearTimeout(timeout);
      }
      if (generation !== profileGeneration()) return;
      shareSessionChange('signed-out');
      set({ signOutState: null });
    },

    refreshSystemInfo: async () => {
      const { tailscaleStatus: previousStatus, systemInfo: before } = get();
      const sysInfo = await getSystemInfo();
      const current = get();
      // A status event or completed toggle can arrive while this snapshot is in flight.
      if (current.tailscaleStatus !== previousStatus) {
        sysInfo.tailscale_url = current.systemInfo?.tailscale_url ?? null;
      }
      const live = current.systemInfo;
      if (
        live &&
        before &&
        (live.mdns_enabled !== before.mdns_enabled ||
          live.mdns_active !== before.mdns_active ||
          live.mdns_url !== before.mdns_url)
      ) {
        sysInfo.mdns_enabled = live.mdns_enabled;
        sysInfo.mdns_active = live.mdns_active;
        sysInfo.mdns_url = live.mdns_url;
      }
      set({
        systemInfo: sysInfo,
        desktopPinLock: sysInfo.desktop_pin_lock,
        powerState: sysInfo.power,
        throttleStatus: sysInfo.throttle ?? null,
      });
    },

    refreshFolders: async () => {
      const folders = await listFolders();
      set({ folders });
    },

    refreshAdminData: async () => {
      if (get().user?.role !== 'admin') return;
      const [adminUsers, adminSettings] = await Promise.all([listAdminUsers(), getAdminSettings()]);
      set({ adminUsers, adminSettings });
    },

    connectWs: () => {
      if (wsClient) {
        wsClient.connect();
        return;
      }
      wsClient = new WsClient({
        onEvent: (event) => {
          get().applyWsEvent(event);
        },
        onSessionChange: (reason) => {
          if (reason === 'expired') get().handleUnauthorized();
          else retireSession('access');
        },
        onHandshakeFailure: () => checkAccess(true),
        onConnectionChange: (connected) => {
          // The library can already be visible when the initial connection fails.
          // Refresh once on recovery, even if no previous socket reached open.
          if (!connected && get().authenticated) wsMissedEvents = true;
          set({ wsConnected: connected });
        },
      });
      wsClient.connect();
    },

    disconnectWs: () => {
      // A batched library refresh must not fire after sign-out (its 401 could sign out the
      // next profile).
      if (folderChangedTimer !== null) {
        clearTimeout(folderChangedTimer);
        folderChangedTimer = null;
      }
      if (wsClient) {
        wsClient.disconnect();
        wsClient = null;
      }
      // A deliberate disconnect (sign-out) is not a dropped connection: the next sign-in
      // loads everything anyway, so don't reload it all again when the socket connects.
      wsMissedEvents = false;
      set({ wsConnected: false });
    },

    applyWsEvent: (event) => {
      switch (event.type) {
        case 'connected': {
          const user = get().user;
          if (user && (event.user_id !== user.id || event.role !== user.role)) {
            retireSession('access');
            return;
          }
          // The server replays running exports immediately after connecting.
          // Drop stale counts first in case the server restarted during a copy.
          set((state) => ({
            wsConnected: true,
            activeJobs: Object.keys(state.activeJobs).some((id) => Number(id) < 0)
              ? Object.fromEntries(
                  Object.entries(state.activeJobs).filter(([id]) => Number(id) >= 0),
                )
              : state.activeJobs,
          }));
          // Back after sleep or a dropped connection: changes made meanwhile (trash, merges,
          // scans) sent no events here, so refresh status and reload the open page.
          if (wsMissedEvents && get().authenticated && get().systemInfo !== null) {
            if (user && user.role !== 'admin') checkAccess(false);
            wsMissedEvents = false;
            void get()
              .refreshSystemInfo()
              .catch(() => {});
            void get()
              .refreshFolders()
              .catch(() => {});
            set((state) => ({
              libraryRevision: state.libraryRevision + 1,
              mediaRefresh: state.mediaRefresh + 1,
            }));
          }
          break;
        }
        case 'heartbeat':
          set((state) => ({
            liveMetrics: {
              uptime_secs: event.uptime_secs,
              process_ram_bytes: event.process_ram_bytes,
              process_cpu_percent: event.process_cpu_percent ?? 0,
              system_cpu_percent: event.system_cpu_percent ?? 0,
              db_size_bytes: event.db_size_bytes,
              active_jobs: event.active_jobs,
              updated_at_ms: Date.now(),
            },
            // No queued jobs left on the server: clear them, but keep in-app tasks such as
            // exports (negative ids), which are not queued jobs and report their own end.
            activeJobs:
              event.active_jobs === 0 && Object.keys(state.activeJobs).some((id) => Number(id) >= 0)
                ? Object.fromEntries(
                    Object.entries(state.activeJobs).filter(([id]) => Number(id) < 0),
                  )
                : state.activeJobs,
            systemInfo:
              state.systemInfo && state.systemInfo.stats.db_size_bytes !== event.db_size_bytes
                ? {
                    ...state.systemInfo,
                    stats: {
                      ...state.systemInfo.stats,
                      db_size_bytes: event.db_size_bytes,
                    },
                  }
                : state.systemInfo,
          }));
          break;
        case 'power_state_changed':
          set((state) => ({
            powerState: event.power,
            systemInfo: state.systemInfo
              ? {
                  ...state.systemInfo,
                  power: event.power,
                }
              : null,
          }));
          break;
        case 'throttle_state_changed':
          set((state) => ({
            throttleStatus: event.throttle,
            powerState: state.powerState
              ? { ...state.powerState, on_battery: event.throttle.on_battery }
              : {
                  sleeping: false,
                  display_asleep: false,
                  session_locked: false,
                  on_battery: event.throttle.on_battery,
                },
            systemInfo: state.systemInfo
              ? {
                  ...state.systemInfo,
                  throttle: event.throttle,
                  power: {
                    ...state.systemInfo.power,
                    on_battery: event.throttle.on_battery,
                  },
                }
              : null,
          }));
          break;
        case 'tailscale_status_changed':
          set((state) => ({
            tailscaleStatus: event.status,
            systemInfo: state.systemInfo
              ? {
                  ...state.systemInfo,
                  tailscale_url: event.status.serve_active ? event.status.https_url : null,
                }
              : null,
          }));
          break;
        case 'settings_changed':
          set((state) => ({
            adminSettings: event.settings,
            desktopPinLock: event.settings.desktop_pin_lock,
            systemInfo: applySettingsChange(state.systemInfo, event),
          }));
          break;
        case 'ai_state_changed':
          liveAiQueue.schedule();
          set((state) => ({
            aiDashboard: state.aiDashboard
              ? {
                  ...state.aiDashboard,
                  state: {
                    ...state.aiDashboard.state,
                    active_vision_tier: event.active_vision_tier,
                    staging_vision_tier: event.staging_vision_tier,
                    paused: event.paused,
                    updated_at_ms: Date.now(),
                  },
                }
              : null,
          }));
          break;
        case 'favorites_changed':
          if (get().authenticated) receiveLiveFavorites(event.asset_ids, event.is_favorite);
          break;
        case 'folder_changed':
          // Scans and drive changes often arrive in bursts: reload the open page once for
          // the whole burst instead of once per message.
          if (folderChangedTimer === null) {
            const sinceLast = Date.now() - folderChangedReloadAt;
            const delay = Math.max(
              FOLDER_CHANGED_DELAY_MS,
              FOLDER_CHANGED_MIN_INTERVAL_MS - sinceLast,
            );
            folderChangedTimer = setTimeout(() => {
              folderChangedTimer = null;
              folderChangedReloadAt = Date.now();
              set((state) => ({
                libraryRevision: state.libraryRevision + 1,
                mediaRefresh: state.mediaRefresh + 1,
              }));
              void get()
                .refreshFolders()
                .catch(() => {});
              void get()
                .refreshSystemInfo()
                .catch(() => {});
            }, delay);
          }
          break;
        case 'job_progress': {
          // Background AI analysis reports per-batch progress under job_id 0. It is not a queued
          // job (the heartbeat would clear it every 5 s and the next batch re-add it), so track it
          // as a steady "analyzing" flag; the AI queue counters show the real progress.
          if (event.job_id === 0) {
            // Model downloads share job 0 but aren't photo analysis.
            if (event.status === 'running' && !event.kind.startsWith('model_download')) {
              markAiBusy();
            }
            liveAiQueue.schedule();
            break;
          }
          const finished =
            event.status === 'completed' ||
            event.status === 'failed' ||
            event.status === 'cancelled';
          // Exports are announced only in the window that started them.
          if (event.kind === 'export' && finished) {
            exportJobFinished(event.job_id, {
              status: event.status,
              processed: event.processed,
              message: event.message,
            });
          }
          set((state) => {
            const nextJobs = { ...state.activeJobs };
            if (
              event.status === 'completed' ||
              event.status === 'failed' ||
              event.status === 'cancelled'
            ) {
              delete nextJobs[event.job_id];
            } else {
              nextJobs[event.job_id] = {
                job_id: event.job_id,
                kind: event.kind,
                status: event.status,
                processed: event.processed,
                total: event.total,
                message: event.message,
                updated_at_ms: Date.now(),
              };
            }
            return { activeJobs: nextJobs };
          });
          if (event.kind === 'folder_scan') {
            liveLibraryCounts.schedule();
          }
          if (event.kind === 'folder_scan') {
            liveAiQueue.schedule();
          }
          break;
        }
        case 'pong':
          break;
      }
    },

    handleUnauthorized: () => {
      if (get().signOutState) return;
      // Requests of the lapsed session still finishing while the desktop signs back in.
      if (desktopReloginInFlight) return;
      // The desktop app signs this computer in by itself at start (unless the PIN lock is on):
      // if its session was revoked or lapsed while open, sign in again the same way instead of
      // leaving the owner on the sign-in screen. Only from a signed-in state, only when that
      // sign-in is the account the desktop signs in as (someone else who signed in here gets
      // the sign-in screen), and once at a time, so a failing sign-in can't loop.
      const desktopRelogin =
        isTauri() &&
        get().authenticated &&
        !get().desktopPinLock &&
        isDesktopAccount(get().user, get().adminUsers);
      cancelStartup();
      leaveProfile();
      set({ ...signedOutState(), bootstrapping: false });
      if (desktopRelogin) {
        desktopReloginInFlight = true;
        void get()
          .bootstrap()
          .finally(() => {
            desktopReloginInFlight = false;
          });
      }
    },

    resetForTest: () => {
      checkingAccess?.abort();
      checkingAccess = null;
      lastHandshakeCheck = -Infinity;
      cancelStartup();
      cancelChatHistory();
      clearProfileMemory();
      clearAiBusy();
      liveLibraryCounts.cancel();
      liveAiQueue.cancel();
      abortActiveChatRequest();
      setUnauthorizedHandler(null);
      desktopReloginInFlight = false;
      cancelSearch();
      chatSeq += 1;
      if (wsClient) {
        wsClient.disconnect();
        wsClient = null;
      }
      set({
        ...initialDataState,
        searchRequest: defaultSearchRequest(),
      });
    },
  };
});
