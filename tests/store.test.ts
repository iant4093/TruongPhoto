// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';
import {
  ApiClientError,
  WsClient,
  deleteFolder,
  getMe,
  loginWithProfilePin,
  logout,
  setUnauthorizedHandler,
  verifyServerPin,
} from '../src/lib/api';
import {
  GB,
  KB,
  MB,
  TB,
  formatBytes,
  formatDateTime,
  formatRelativeTime,
  formatUptime,
} from '../src/lib/format';
import { useSlideshow } from '../src/components/Slideshow';
import { useChatDrafts, setChatDraft } from '../src/store/chatDrafts';
import { useFeedback } from '../src/store/feedback';
import { selectJobLabel, useAppStore, watchAiDashboard } from '../src/store/useAppStore';
import type {
  AdminUserView,
  AppSettings,
  AuthStatusResponse,
  FolderView,
  SetupStatusResponse,
  SystemInfoResponse,
  UserPublic,
} from '../src/types/api';

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: tauriMocks.invoke,
}));

function jsonResponse(body: unknown, status = 200, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      'Content-Type': 'application/json',
      ...headers,
    },
  });
}

const sampleAdmin: UserPublic = {
  id: 'u-admin',
  username: 'ian',
  display_name: 'Ian',
  role: 'admin',
  avatar_color: '#4a4a4a',
};

const sampleViewer: UserPublic = {
  id: 'u-viewer',
  username: 'guest',
  display_name: 'Guest',
  role: 'viewer',
  avatar_color: '#556b5d',
};

const sampleSystemInfo: SystemInfoResponse = {
  version: '0.1.0',
  platform: 'macos',
  arch: 'aarch64',
  hostname: 'MacBook.local',
  port: 38420,
  lan_urls: ['http://192.168.1.10:38420'],
  mdns_enabled: true,
  mdns_active: true,
  mdns_url: 'http://truongphoto.local:38420',
  desktop_pin_lock: false,
  hardware: {
    total_ram_bytes: 32 * GB,
    cpu_cores: 12,
    recommended_vision_tier: 'tier2',
    recommended_chat_tier: 'tier3',
  },
  stats: {
    asset_count: 10,
    folder_count: 1,
    db_size_bytes: 163840,
  },
  power: {
    sleeping: false,
    display_asleep: false,
    session_locked: false,
    on_battery: false,
  },
};

const sampleFolders: FolderView[] = [
  {
    id: 'f-1',
    name: 'Pictures',
    root_path: '/Users/ian/Pictures',
    volume_uuid: 'VOL-123',
    volume_label: 'Macintosh HD',
    is_managed_uploads: false,
    allow_disk_delete: false,
    is_offline: false,
    last_scanned_at_ms: 1700000000000,
    asset_count: 10,
    created_at_ms: 1700000000000,
  },
];

const sampleAdminUsers: AdminUserView[] = [
  {
    id: 'u-admin',
    username: 'ian',
    display_name: 'Ian',
    role: 'admin',
    avatar_color: '#4a4a4a',
    disabled_at_ms: null,
    allowed_folder_ids: [],
    created_at_ms: 1700000000000,
  },
];

const sampleSettings: AppSettings = {
  port: 38420,
  mdns_enabled: true,
  mdns_hostname: 'truongphoto.local',
  desktop_pin_lock: false,
  managed_uploads_dir: '/data/uploads',
  thumbnails_dir: '/data/thumbnails',
  cache_dir: '/data/cache',
  cache_limit_gb: 10,
  backup_dir: '/data/backups',
  backup_keep_count: 7,
  video_max_frames: 30,
  ai_tier_vision: 'tier2',
  ai_tier_chat: 'tier2',
};

class MockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: MockWebSocket[] = [];

  readonly url: string;
  readyState = MockWebSocket.CONNECTING;
  sent: string[] = [];
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    MockWebSocket.instances.push(this);
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(): void {
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({} as CloseEvent);
  }

  simulateOpen(): void {
    this.readyState = MockWebSocket.OPEN;
    this.onopen?.({} as Event);
  }

  simulateMessage(payload: unknown): void {
    this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent);
  }

  simulateDrop(): void {
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({} as CloseEvent);
  }
}

beforeEach(() => {
  localStorage.removeItem('tp.librarySession');
  MockWebSocket.instances = [];
  vi.stubGlobal('WebSocket', MockWebSocket as unknown as typeof WebSocket);
  delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  tauriMocks.invoke.mockReset();
  useAppStore.getState().resetForTest();
});

afterEach(() => {
  useAppStore.getState().resetForTest();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('format.ts', () => {
  it('formats byte sizes across units', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(-5)).toBe('—');
    expect(formatBytes(Number.NaN)).toBe('—');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(2 * KB)).toBe('2.0 KB');
    expect(formatBytes(5.5 * MB)).toBe('5.5 MB');
    expect(formatBytes(1.25 * GB)).toBe('1.25 GB');
    expect(formatBytes(2.5 * TB)).toBe('2.50 TB');
  });

  it('formats uptime durations cleanly', () => {
    expect(formatUptime(-1)).toBe('0s');
    expect(formatUptime(42)).toBe('42s');
    expect(formatUptime(125)).toBe('2m 5s');
    expect(formatUptime(120)).toBe('2m');
    expect(formatUptime(3660)).toBe('1h 1m');
    expect(formatUptime(86400 + 7200)).toBe('1d 2h');
  });

  it('formats relative and date-time timestamps', () => {
    const now = 1_700_000_000_000;
    expect(formatRelativeTime(now - 3_000, now)).toBe('Just now');
    expect(formatRelativeTime(now - 25_000, now)).toBe('Just now');
    expect(formatRelativeTime(now - 5 * 60_000, now)).toBe('5m ago');
    expect(formatRelativeTime(now - 3 * 3600_000, now)).toBe('3h ago');
    expect(formatRelativeTime(now - 4 * 86400_000, now)).toBe('4d ago');
    expect(formatRelativeTime(now + 120_000, now)).toBe('in 2m');
    expect(formatRelativeTime(0, now)).toBe('Never');
    expect(formatDateTime(0)).toBe('—');
    expect(formatDateTime(now)).not.toBe('—');
  });
});

describe('api.ts', () => {
  it('parses unified error envelope and Retry-After header', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        jsonResponse(
          {
            error: {
              code: 'RATE_LIMITED',
              message: 'Too many failed attempts',
              details: { retry_after_secs: 16 },
            },
          },
          429,
          { 'Retry-After': '32' },
        ),
      ),
    );

    let caught: unknown;
    try {
      await verifyServerPin('000000');
    } catch (err) {
      caught = err;
    }

    expect(caught).toBeInstanceOf(ApiClientError);
    const apiErr = caught as ApiClientError;
    expect(apiErr.status).toBe(429);
    expect(apiErr.code).toBe('RATE_LIMITED');
    expect(apiErr.message).toBe('Too many failed attempts');
    expect(apiErr.retryAfterSecs).toBe(32);
    expect(apiErr.details).toEqual({ retry_after_secs: 16 });
  });

  it('falls back to details.retry_after_secs when Retry-After header is absent', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        jsonResponse(
          {
            error: {
              code: 'RATE_LIMITED',
              message: 'Slow down',
              details: { retry_after_secs: 8 },
            },
          },
          429,
        ),
      ),
    );

    await expect(verifyServerPin('111111')).rejects.toMatchObject({
      status: 429,
      code: 'RATE_LIMITED',
      retryAfterSecs: 8,
    });
  });

  it('invokes unauthorized handler on 401 for protected endpoints but not on PIN login', async () => {
    const onUnauthorized = vi.fn();
    setUnauthorizedHandler(onUnauthorized);

    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValue(
          jsonResponse(
            { error: { code: 'UNAUTHORIZED', message: 'Invalid PIN', details: null } },
            401,
          ),
        ),
    );

    await expect(
      loginWithProfilePin({ user_id: 'u1', profile_pin: '9999' }),
    ).rejects.toBeInstanceOf(ApiClientError);
    expect(onUnauthorized).not.toHaveBeenCalled();

    await expect(getMe()).rejects.toBeInstanceOf(ApiClientError);
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
  });

  it('handles 204 No Content responses without JSON parsing errors', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 204 })));

    await expect(logout()).resolves.toBeUndefined();
    await expect(deleteFolder('f-1')).resolves.toBeUndefined();
  });

  it.each(['opening', 'waiting for a pong'])(
    'retries a stalled socket while %s even when the browser never signals close',
    (phase) => {
      vi.useFakeTimers();
      const onHandshakeFailure = vi.fn();
      const onConnectionChange = vi.fn();
      const onEvent = vi.fn();
      const client = new WsClient({ onHandshakeFailure, onConnectionChange, onEvent });
      client.connect();
      const stale = MockWebSocket.instances[0];
      const lateOpen = stale.onopen;
      const lateClose = stale.onclose;
      const lateMessage = stale.onmessage;
      const close = vi.spyOn(stale, 'close').mockImplementation(() => {
        stale.readyState = MockWebSocket.CLOSING;
      });
      if (phase === 'waiting for a pong') {
        stale.simulateOpen();
        client.sendPing();
      }
      vi.advanceTimersByTime(9999);
      expect(close).not.toHaveBeenCalled();
      vi.advanceTimersByTime(1);
      expect(close).toHaveBeenCalledTimes(1);
      expect(onConnectionChange).toHaveBeenLastCalledWith(false);
      expect(onHandshakeFailure).toHaveBeenCalledTimes(phase === 'opening' ? 1 : 0);
      vi.advanceTimersByTime(1000);
      expect(MockWebSocket.instances).toHaveLength(2);
      const current = MockWebSocket.instances[1];
      current.simulateOpen();
      lateOpen?.({} as Event);
      lateMessage?.({ data: JSON.stringify({ type: 'heartbeat' }) } as MessageEvent);
      lateClose?.({} as CloseEvent);
      expect(onEvent).not.toHaveBeenCalled();
      expect(onConnectionChange).toHaveBeenLastCalledWith(true);
      client.sendPing();
      current.simulateMessage({ type: 'pong' });
      vi.advanceTimersByTime(11000);
      expect(current.readyState).toBe(MockWebSocket.OPEN);
      expect(MockWebSocket.instances).toHaveLength(2);
      client.disconnect();
      expect(vi.getTimerCount()).toBe(0);
    },
  );

  it('reconnects WsClient with exponential backoff and sends periodic ping', () => {
    vi.useFakeTimers();
    const events: string[] = [];
    const states: boolean[] = [];

    const client = new WsClient({
      url: 'ws://127.0.0.1:38420/api/ws',
      onEvent: (ev) => events.push(ev.type),
      onConnectionChange: (c) => states.push(c),
    });

    client.connect();
    expect(MockWebSocket.instances).toHaveLength(1);

    const ws1 = MockWebSocket.instances[0];
    ws1.simulateOpen();
    expect(states.at(-1)).toBe(true);

    ws1.simulateMessage({ type: 'pong' });
    expect(events).toEqual(['pong']);

    vi.advanceTimersByTime(25_000);
    expect(ws1.sent).toEqual(['{"type":"ping"}']);

    // Drop connection -> first backoff is 1000ms
    ws1.simulateDrop();
    expect(states.at(-1)).toBe(false);

    vi.advanceTimersByTime(999);
    expect(MockWebSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(2);

    // Drop second attempt before opening -> second backoff is 2000ms
    MockWebSocket.instances[1].simulateDrop();
    vi.advanceTimersByTime(1999);
    expect(MockWebSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(3);

    client.disconnect();
    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(3);
  });
});

describe('useAppStore.ts', () => {
  it('does not reload the library again when the socket connects after a sign-out', () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => jsonResponse({}, 404)),
    );
    useAppStore.setState({ authenticated: true, user: sampleAdmin, systemInfo: sampleSystemInfo });
    useAppStore.getState().connectWs();
    MockWebSocket.instances[0].simulateOpen();
    expect(useAppStore.getState().wsConnected).toBe(true);

    // Signing out closes the socket on purpose; signing back in connects a new one.
    useAppStore.getState().disconnectWs();
    useAppStore.getState().connectWs();
    const revision = useAppStore.getState().libraryRevision;
    useAppStore.getState().applyWsEvent({
      type: 'connected',
      server_version: '1.0.0',
      user_id: sampleAdmin.id,
      role: 'admin',
    });
    expect(useAppStore.getState().libraryRevision).toBe(revision);
  });

  it('rebuilds export activity on reconnect without losing other queued jobs', () => {
    useAppStore.setState({ authenticated: true, user: sampleAdmin });
    const apply = useAppStore.getState().applyWsEvent;
    const progress = {
      type: 'job_progress',
      kind: 'export',
      status: 'running',
      processed: 8,
      total: 20,
      message: null,
    } as const;
    apply({ ...progress, job_id: -1 });
    apply({ ...progress, kind: 'folder_scan', job_id: 1 });
    expect(selectJobLabel(useAppStore.getState())).toBe('Exporting…');
    apply({ type: 'connected', server_version: '1.0.0', user_id: sampleAdmin.id, role: 'admin' });
    expect(Object.keys(useAppStore.getState().activeJobs)).toEqual(['1']);
    expect(selectJobLabel(useAppStore.getState())).toBe('Indexing…');
    apply({ ...progress, job_id: -2 });
    expect(useAppStore.getState().activeJobs[-2].processed).toBe(8);
  });

  it('clears a profile immediately and keeps a failed sign-out hidden across reload until retry', async () => {
    onTestFinished(() => sessionStorage.removeItem('tp.signOutPending'));
    let fail!: (err: Error) => void;
    const requests: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (path: string) => {
        requests.push(path);
        if (path === '/api/chat/release') return new Response(null, { status: 204 });
        if (path === '/api/auth/logout' && requests.length === 2)
          return new Promise<Response>((_, reject) => {
            fail = reject;
          });
        if (path === '/api/auth/logout') return new Response(null, { status: 204 });
        throw new Error('Unexpected network call');
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      bootstrapping: false,
      user: sampleAdmin,
      activeNav: 'chat',
      searchQuery: 'old query',
      folders: sampleFolders,
      lightboxAssetIds: ['old'],
      lightboxAssetId: 'old',
    });
    useSlideshow.getState().start(['old'], 'Private memory');
    useFeedback.getState().push({ message: 'Old feedback', tone: 'info' });
    setChatDraft(null, 'Private draft');
    const pending = useAppStore.getState().logout();
    expect(localStorage.getItem('tp.librarySession')).toBe('signing-out');
    expect(useAppStore.getState()).toMatchObject({
      signOutState: 'pending',
      authenticated: false,
      user: null,
      folders: [],
      lightboxAssetIds: [],
      searchQuery: '',
    });
    expect(useSlideshow.getState().ids).toHaveLength(0);
    expect(useFeedback.getState().toasts).toHaveLength(0);
    expect(useChatDrafts.getState().drafts.size).toBe(0);
    useAppStore.getState().handleUnauthorized();
    await useAppStore.getState().logout();
    expect(requests).toEqual(['/api/chat/release', '/api/auth/logout']);
    fail(new TypeError('Failed to fetch'));
    await pending;
    expect(useAppStore.getState().signOutState).toBe('unconfirmed');
    useAppStore.getState().resetForTest();
    await useAppStore.getState().bootstrap();
    expect(requests).toHaveLength(2);
    expect(useAppStore.getState()).toMatchObject({
      signOutState: 'unconfirmed',
      bootstrapping: false,
      authenticated: false,
    });
    await useAppStore.getState().logout();
    expect(requests).toHaveLength(3);
    expect(localStorage.getItem('tp.librarySession')).toBe('signed-out');
    expect(useAppStore.getState()).toMatchObject({ signOutState: null, authenticated: false });
    expect(sessionStorage.getItem('tp.signOutPending')).toBeNull();
  });

  it.each([4001, 4003])(
    'closes an idle profile on a session close (%i) without reconnecting',
    (code) => {
      vi.useFakeTimers();
      useAppStore.setState({
        authenticated: true,
        initialized: true,
        bootstrapping: false,
        user: sampleViewer,
        folders: sampleFolders,
        lightboxAssetId: 'old',
      });
      useAppStore.getState().connectWs();
      const socket = MockWebSocket.instances[0];
      socket.simulateOpen();
      socket.onclose?.({ code } as CloseEvent);
      expect(useAppStore.getState()).toMatchObject({
        wsConnected: false,
        authenticated: false,
        folders: [],
        user: null,
        lightboxAssetId: null,
        sessionChanged: code === 4003,
      });
      vi.advanceTimersByTime(100_000);
      expect(MockWebSocket.instances).toHaveLength(1);
    },
  );

  it('catches up once when the very first live connection failed during page load', async () => {
    vi.useFakeTimers();
    const paths: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (path: string) => {
        paths.push(path);
        if (path === '/api/auth/me')
          return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
        if (path === '/api/folders') return jsonResponse({ items: [] });
        return jsonResponse(sampleSystemInfo);
      }),
    );
    useAppStore.setState({
      authenticated: true,
      initialized: true,
      bootstrapping: false,
      systemInfo: sampleSystemInfo,
      user: sampleAdmin,
      allowedFolderIds: null,
      libraryRevision: 4,
    });
    useAppStore.getState().connectWs();
    MockWebSocket.instances[0].simulateDrop();
    await vi.advanceTimersByTimeAsync(1000);
    MockWebSocket.instances[1].simulateDrop();
    await vi.advanceTimersByTimeAsync(2000);
    expect(useAppStore.getState().libraryRevision).toBe(4);
    const live = MockWebSocket.instances[2];
    live.simulateOpen();
    const greeting = {
      type: 'connected',
      server_version: '1.0.0',
      user_id: sampleAdmin.id,
      role: sampleAdmin.role,
    };
    live.simulateMessage(greeting);
    live.simulateMessage(greeting);
    await vi.advanceTimersByTimeAsync(10);
    expect(useAppStore.getState()).toMatchObject({
      authenticated: true,
      wsConnected: true,
      libraryRevision: 5,
    });
    expect(paths.filter((p) => p === '/api/folders')).toHaveLength(1);
  });

  it('keeps the profile through a network outage but checks missed folder changes on reconnect', async () => {
    vi.useFakeTimers();
    const paths: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (path: string) => {
        paths.push(path);
        if (path === '/api/auth/me' && paths.length === 1) throw new TypeError('Offline');
        if (path === '/api/auth/me')
          return jsonResponse({ user: sampleViewer, allowed_folder_ids: [] });
        if (path === '/api/folders') return jsonResponse({ items: [] });
        return jsonResponse(sampleSystemInfo);
      }),
    );
    useAppStore.setState({
      authenticated: true,
      initialized: true,
      bootstrapping: false,
      systemInfo: sampleSystemInfo,
      user: sampleViewer,
      allowedFolderIds: ['old'],
      folders: sampleFolders,
    });
    useAppStore.getState().connectWs();
    MockWebSocket.instances[0].simulateOpen();
    MockWebSocket.instances[0].simulateDrop();
    await vi.advanceTimersByTimeAsync(1000);
    MockWebSocket.instances[1].simulateDrop();
    await vi.advanceTimersByTimeAsync(2000);
    MockWebSocket.instances[2].simulateDrop();
    await vi.advanceTimersByTimeAsync(4000);
    expect(paths).toEqual(['/api/auth/me']);
    expect(useAppStore.getState()).toMatchObject({ authenticated: true, user: sampleViewer });
    const reconnected = MockWebSocket.instances[3];
    reconnected.simulateOpen();
    reconnected.simulateMessage({
      type: 'connected',
      server_version: '1.0.0',
      user_id: sampleViewer.id,
      role: sampleViewer.role,
    });
    await vi.advanceTimersByTimeAsync(10);
    expect(paths.filter((path) => path === '/api/auth/me')).toHaveLength(2);
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      folders: [],
      user: null,
      sessionChanged: true,
    });
  });

  it('discards the previous profile if a restored socket belongs to a different user', () => {
    useAppStore.setState({
      authenticated: true,
      user: sampleAdmin,
      adminUsers: [],
      systemInfo: sampleSystemInfo,
    });
    useAppStore.getState().applyWsEvent({
      type: 'connected',
      server_version: '1.0.0',
      user_id: sampleViewer.id,
      role: sampleViewer.role,
    });
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      systemInfo: null,
      sessionChanged: true,
      user: null,
    });
  });

  it('retires a second tab on sign-out and does not open a replacement profile automatically', async () => {
    const stop = useAppStore.getState().observeSession();
    onTestFinished(stop);
    const network = vi.fn();
    vi.stubGlobal('fetch', network);
    useAppStore.setState({
      authenticated: true,
      initialized: true,
      bootstrapping: false,
      user: sampleAdmin,
      lightboxAssetId: 'private',
      activeNav: 'chat',
      folders: sampleFolders,
    });
    useAppStore.getState().connectWs();
    MockWebSocket.instances[0].simulateOpen();
    setChatDraft(null, 'Private message');
    const key = 'tp.librarySession';
    localStorage.setItem(key, 'signing-out');
    window.dispatchEvent(new StorageEvent('storage', { key }));
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      user: null,
      folders: [],
      activeNav: 'timeline',
      lightboxAssetId: null,
      wsConnected: false,
      signOutState: 'unconfirmed',
    });
    expect(useChatDrafts.getState().drafts.size).toBe(0);
    expect(MockWebSocket.instances[0].readyState).toBe(MockWebSocket.CLOSED);
    // A fresh tab cannot use the still-valid cookie while offline sign-out is pending.
    useAppStore.getState().resetForTest();
    await useAppStore.getState().bootstrap();
    expect(useAppStore.getState().signOutState).toBe('unconfirmed');
    localStorage.setItem(key, 'signed-out');
    window.dispatchEvent(new Event('pageshow'));
    expect(useAppStore.getState()).toMatchObject({
      signOutState: null,
      authenticated: false,
      sessionChanged: false,
    });
    localStorage.setItem(key, 'signed-in-7');
    window.dispatchEvent(new StorageEvent('storage', { key, newValue: 'signing-out' }));
    expect(useAppStore.getState()).toMatchObject({
      signOutState: null,
      authenticated: false,
      sessionChanged: true,
    });
    expect(network).not.toHaveBeenCalled();
    stop();
    localStorage.setItem(key, 'signed-out');
    window.dispatchEvent(new StorageEvent('storage', { key }));
    expect(useAppStore.getState().sessionChanged).toBe(true);
  });

  it('discards a startup that finishes after another tab signs out', async () => {
    const stop = useAppStore.getState().observeSession();
    onTestFinished(stop);
    let resolve!: (res: Response) => void;
    const response = new Promise<Response>((finish) => {
      resolve = finish;
    });
    const network = vi.fn(() => response);
    vi.stubGlobal('fetch', network);
    const starting = useAppStore.getState().bootstrap();
    localStorage.setItem('tp.librarySession', 'signed-out');
    window.dispatchEvent(new StorageEvent('storage', { key: 'tp.librarySession' }));
    resolve(jsonResponse({ authenticated: true, initialized: true }));
    await starting;
    expect(network).toHaveBeenCalledTimes(1);
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      bootstrapping: false,
      bootstrapError: null,
    });
  });

  it('keeps the tab-only retry marker when shared storage is unavailable', async () => {
    onTestFinished(() => sessionStorage.removeItem('tp.signOutPending'));
    vi.stubGlobal('localStorage', undefined);
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockRejectedValueOnce(new Error('offline'))
        .mockResolvedValueOnce(new Response(null, { status: 204 })),
    );
    await useAppStore.getState().logout();
    expect(sessionStorage.getItem('tp.signOutPending')).toBe('1');
    useAppStore.getState().resetForTest();
    await useAppStore.getState().bootstrap();
    expect(useAppStore.getState().signOutState).toBe('unconfirmed');
    await useAppStore.getState().logout();
    expect(sessionStorage.getItem('tp.signOutPending')).toBeNull();
  });

  it('offers a retry when logout stalls and accepts an already expired session', async () => {
    onTestFinished(() => sessionStorage.removeItem('tp.signOutPending'));
    vi.useFakeTimers();
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      bootstrapping: false,
      user: sampleViewer,
    });
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockImplementationOnce(
          (_path: string, init: RequestInit) =>
            new Promise((_, reject) => {
              init.signal!.addEventListener('abort', () =>
                reject(new DOMException('Aborted', 'AbortError')),
              );
            }),
        )
        .mockResolvedValueOnce(jsonResponse({}, 401)),
    );
    const pending = useAppStore.getState().logout();
    await vi.advanceTimersByTimeAsync(12_001);
    await pending;
    expect(useAppStore.getState().signOutState).toBe('unconfirmed');
    await useAppStore.getState().logout();
    expect(useAppStore.getState().signOutState).toBeNull();
  });

  it('coalesces simultaneous starts, times out stalled reads and ignores a late reply after retry', async () => {
    vi.useFakeTimers();
    let finish!: (value: Response) => void;
    let active: AbortSignal | null = null;
    let first = true;
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === '/api/auth/status')
        return jsonResponse({ initialized: true, authenticated: true });
      if (url === '/api/auth/me')
        return jsonResponse({ user: sampleViewer, allowed_folder_ids: ['f-1'] });
      if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
      if (url === '/api/folders' && first) {
        first = false;
        active = init!.signal!;
        // Simulate a response that ignores the browser's cancellation.
        return new Promise<Response>((resolve) => {
          finish = resolve;
        });
      }
      if (url === '/api/folders') return jsonResponse({ items: sampleFolders });
      throw new Error(`Unexpected fetch ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);
    const start = useAppStore.getState().bootstrap;
    const opening = start();
    expect(start()).toBe(opening);
    await vi.advanceTimersByTimeAsync(15_001);
    await opening;
    expect(active).toMatchObject({ aborted: true });
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(useAppStore.getState()).toMatchObject({
      bootstrapping: false,
      authenticated: false,
      bootstrapError: expect.stringMatching(/timed out/i),
    });
    await start();
    finish(jsonResponse({}, 401));
    await vi.advanceTimersByTimeAsync(1);
    expect(useAppStore.getState()).toMatchObject({
      authenticated: true,
      user: sampleViewer,
      folders: sampleFolders,
      bootstrapError: null,
    });
    expect(MockWebSocket.instances).toHaveLength(1);
  });

  it('does not send a desktop sign-in if the bridge finishes after sign-out', async () => {
    (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__ =
      {};
    let finish!: (value: object) => void;
    tauriMocks.invoke.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url === '/api/auth/status')
        return jsonResponse({ initialized: true, authenticated: false, desktop_pin_lock: false });
      if (url === '/api/auth/logout') return new Response(null, { status: 204 });
      throw new Error(`Unexpected fetch ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);
    const opening = useAppStore.getState().bootstrap();
    await vi.waitFor(() => expect(tauriMocks.invoke).toHaveBeenCalledTimes(1));
    await useAppStore.getState().logout();
    await opening;
    finish({ desktop_bootstrap_token: 'obsolete' });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(fetchMock.mock.calls.map(([url]) => url)).toEqual([
      '/api/auth/status',
      '/api/auth/logout',
    ]);
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      bootstrapping: false,
      bootstrapError: null,
      signOutState: null,
    });
  });

  it('aborts sibling reads when an admin setting cannot load and clears the timer', async () => {
    vi.useFakeTimers();
    let sibling: AbortSignal | null = null;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        switch (String(input)) {
          case '/api/auth/status':
            return jsonResponse({ initialized: true, authenticated: true });
          case '/api/auth/me':
            return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
          case '/api/system/info?compact=true':
            return jsonResponse(sampleSystemInfo);
          case '/api/folders':
            return jsonResponse({ items: sampleFolders });
          case '/api/admin/users':
            sibling = init!.signal!;
            return new Promise<Response>(() => {});
          case '/api/admin/settings':
            return jsonResponse({ error: { message: 'Server unavailable' } }, 503);
          default:
            throw new Error('Unexpected fetch');
        }
      }),
    );
    await useAppStore.getState().bootstrap();
    expect(useAppStore.getState()).toMatchObject({
      authenticated: false,
      bootstrapping: false,
      bootstrapError: 'Server unavailable',
    });
    expect(sibling).toMatchObject({ aborted: true });
    expect(vi.getTimerCount()).toBe(0);
  });

  it('bootstraps uninitialized server into SetupWizard state', async () => {
    const authStatus: AuthStatusResponse = {
      initialized: false,
      authenticated: false,
      server_gate_passed: false,
      desktop_pin_lock: false,
      user: null,
      profiles: null,
    };
    const setupStatus: SetupStatusResponse = {
      initialized: false,
      is_direct_loopback: true,
      hardware: sampleSystemInfo.hardware,
      default_paths: {
        managed_uploads_dir: '/data/uploads',
        thumbnails_dir: '/data/thumbnails',
        cache_dir: '/data/cache',
        backup_dir: '/data/backups',
      },
    };

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url === '/api/auth/status') return jsonResponse(authStatus);
      if (url === '/api/setup/status') return jsonResponse(setupStatus);
      throw new Error(`Unexpected fetch: ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);

    await useAppStore.getState().bootstrap();

    const state = useAppStore.getState();
    expect(state.bootstrapping).toBe(false);
    expect(state.initialized).toBe(false);
    expect(state.authenticated).toBe(false);
    expect(state.setupStatus).toEqual(setupStatus);
  });

  it('auto-authenticates in Tauri desktop when desktop_pin_lock is false', async () => {
    (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__ =
      {};
    tauriMocks.invoke.mockResolvedValue({
      api_base_url: 'http://127.0.0.1:38420',
      desktop_bootstrap_token: 'secret-token',
      port: 38420,
      mdns_url: 'http://truongphoto.local:38420',
      version: '0.1.0',
      platform: 'macos',
    });

    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: false,
      server_gate_passed: false,
      desktop_pin_lock: false,
      user: null,
      profiles: null,
    };

    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === '/api/auth/status') return jsonResponse(authStatus);
      if (url === '/api/auth/desktop-bootstrap') {
        expect(JSON.parse(String(init?.body))).toEqual({ token: 'secret-token' });
        return jsonResponse({ user: sampleAdmin, session_expires_at_ms: 9999999999999 });
      }
      if (url === '/api/auth/me')
        return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
      if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
      if (url === '/api/folders') return jsonResponse({ items: sampleFolders });
      if (url === '/api/admin/users') return jsonResponse({ items: sampleAdminUsers });
      if (url === '/api/admin/settings') return jsonResponse(sampleSettings);
      throw new Error(`Unexpected fetch: ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);

    await useAppStore.getState().bootstrap();

    const state = useAppStore.getState();
    expect(tauriMocks.invoke).toHaveBeenCalledWith('get_desktop_bootstrap', undefined);
    expect(state.bootstrapping).toBe(false);
    expect(state.initialized).toBe(true);
    expect(state.authenticated).toBe(true);
    expect(state.user).toEqual(sampleAdmin);
    expect(state.folders).toEqual(sampleFolders);
    expect(state.adminUsers).toEqual(sampleAdminUsers);
    expect(state.adminSettings).toEqual(sampleSettings);
    expect(MockWebSocket.instances).toHaveLength(1);
  });

  it('signs the desktop back in by itself when its session lapses while open', async () => {
    (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__ =
      {};
    tauriMocks.invoke.mockResolvedValue({
      api_base_url: 'http://127.0.0.1:38420',
      desktop_bootstrap_token: 'secret-token',
      port: 38420,
      mdns_url: 'http://truongphoto.local:38420',
      version: '0.1.0',
      platform: 'macos',
    });
    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: false,
      server_gate_passed: false,
      desktop_pin_lock: false,
      user: null,
      profiles: null,
    };
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url === '/api/auth/status') return jsonResponse(authStatus);
      if (url === '/api/auth/desktop-bootstrap') {
        return jsonResponse({ user: sampleAdmin, session_expires_at_ms: 9999999999999 });
      }
      if (url === '/api/auth/me')
        return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
      if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
      if (url === '/api/folders') return jsonResponse({ items: sampleFolders });
      if (url === '/api/admin/users') return jsonResponse({ items: sampleAdminUsers });
      if (url === '/api/admin/settings') return jsonResponse(sampleSettings);
      throw new Error(`Unexpected fetch: ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);
    await useAppStore.getState().bootstrap();
    expect(useAppStore.getState().authenticated).toBe(true);
    tauriMocks.invoke.mockClear();

    useAppStore.getState().handleUnauthorized();
    // A second 401 from the old session while signing back in is ignored.
    useAppStore.getState().handleUnauthorized();
    expect(useAppStore.getState().bootstrapping).toBe(true);

    await vi.waitFor(() => {
      expect(tauriMocks.invoke).toHaveBeenCalledWith('get_desktop_bootstrap', undefined);
      expect(useAppStore.getState().authenticated).toBe(true);
      expect(useAppStore.getState().bootstrapping).toBe(false);
    });
    expect(tauriMocks.invoke).toHaveBeenCalledTimes(1);

    // Someone other than the desktop's own account signed in here: back to the sign-in screen.
    tauriMocks.invoke.mockClear();
    useAppStore.setState({ user: sampleViewer });
    useAppStore.getState().handleUnauthorized();
    await Promise.resolve();
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
    expect(useAppStore.getState().authenticated).toBe(false);
  });

  it('skips auto-auth in Tauri when desktop_pin_lock is true', async () => {
    (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__ =
      {};

    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: false,
      server_gate_passed: false,
      desktop_pin_lock: true,
      user: null,
      profiles: null,
    };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        if (String(input) === '/api/auth/status') return jsonResponse(authStatus);
        throw new Error(`Unexpected fetch: ${String(input)}`);
      }),
    );

    await useAppStore.getState().bootstrap();

    const state = useAppStore.getState();
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
    expect(state.authenticated).toBe(false);
    expect(state.desktopPinLock).toBe(true);
  });

  it('loads viewer session without fetching admin endpoints', async () => {
    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: true,
      server_gate_passed: true,
      desktop_pin_lock: false,
      user: sampleViewer,
      profiles: null,
    };

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url === '/api/auth/status') return jsonResponse(authStatus);
      if (url === '/api/auth/me') {
        return jsonResponse({ user: sampleViewer, allowed_folder_ids: ['f-1'] });
      }
      if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
      if (url === '/api/folders') return jsonResponse({ items: sampleFolders });
      throw new Error(`Unexpected fetch: ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);

    await useAppStore.getState().bootstrap();

    const state = useAppStore.getState();
    expect(state.authenticated).toBe(true);
    expect(state.user).toEqual(sampleViewer);
    expect(state.allowedFolderIds).toEqual(['f-1']);
    expect(state.adminUsers).toEqual([]);
    expect(state.adminSettings).toBeNull();
  });

  it('updates liveMetrics, powerState, and settings from WebSocket events and handles 401 session expiration', async () => {
    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: true,
      server_gate_passed: true,
      desktop_pin_lock: false,
      user: sampleAdmin,
      profiles: null,
    };

    let expireSession = false;
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (expireSession) {
        return jsonResponse(
          { error: { code: 'UNAUTHORIZED', message: 'Session expired', details: null } },
          401,
        );
      }
      if (url === '/api/auth/status') return jsonResponse(authStatus);
      if (url === '/api/auth/me')
        return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
      if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
      if (url === '/api/folders') return jsonResponse({ items: sampleFolders });
      if (url === '/api/admin/users') return jsonResponse({ items: sampleAdminUsers });
      if (url === '/api/admin/settings') return jsonResponse(sampleSettings);
      throw new Error(`Unexpected fetch: ${url}`);
    });
    vi.stubGlobal('fetch', fetchMock);

    await useAppStore.getState().bootstrap();
    const ws = MockWebSocket.instances[0];
    ws.simulateOpen();

    ws.simulateMessage({
      type: 'heartbeat',
      uptime_secs: 120,
      process_ram_bytes: 50 * MB,
      db_size_bytes: 204800,
      active_jobs: 2,
    });

    expect(useAppStore.getState().liveMetrics).toMatchObject({
      uptime_secs: 120,
      process_ram_bytes: 50 * MB,
      db_size_bytes: 204800,
      active_jobs: 2,
    });
    expect(useAppStore.getState().systemInfo?.stats.db_size_bytes).toBe(204800);

    ws.simulateMessage({
      type: 'power_state_changed',
      power: { sleeping: false, display_asleep: true, session_locked: false, on_battery: true },
    });
    expect(useAppStore.getState().powerState).toEqual({
      sleeping: false,
      display_asleep: true,
      session_locked: false,
      on_battery: true,
    });
    expect(useAppStore.getState().systemInfo?.power.on_battery).toBe(true);

    ws.simulateMessage({
      type: 'settings_changed',
      settings: { ...sampleSettings, desktop_pin_lock: true, mdns_enabled: false },
    });
    expect(useAppStore.getState().desktopPinLock).toBe(true);
    expect(useAppStore.getState().systemInfo?.mdns_enabled).toBe(false);

    expect(useAppStore.getState().systemInfo?.mdns_url).toBeNull();
    expect(useAppStore.getState().systemInfo?.mdns_active).toBe(false);
    ws.simulateMessage({
      type: 'settings_changed',
      settings: sampleSettings,
      mdns: { active: true, url: 'http://photos.local:38420' },
    });
    expect(useAppStore.getState().systemInfo?.mdns_url).toBe('http://photos.local:38420');
    ws.simulateMessage({ type: 'settings_changed', settings: sampleSettings });
    expect(useAppStore.getState().systemInfo?.mdns_url).toBe('http://photos.local:38420');
    ws.simulateMessage({
      type: 'settings_changed',
      settings: sampleSettings,
      mdns: { active: false, url: null },
    });
    expect(useAppStore.getState().systemInfo?.mdns_url).toBeNull();
    expect(useAppStore.getState().systemInfo?.mdns_active).toBe(false);

    // Simulate session expiration on an authenticated refresh
    expireSession = true;
    await expect(useAppStore.getState().refreshFolders()).rejects.toBeInstanceOf(ApiClientError);

    const afterExpire = useAppStore.getState();
    expect(afterExpire.authenticated).toBe(false);
    expect(afterExpire.user).toBeNull();
    expect(afterExpire.folders).toEqual([]);
    expect(afterExpire.wsConnected).toBe(false);
  });
});

describe('live library counters', () => {
  it('refreshes photo count, folders and AI queue while a scan streams progress (throttled)', async () => {
    vi.useFakeTimers();
    const urls: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        urls.push(url);
        if (url === '/api/system/info?compact=true') {
          return jsonResponse({
            ...sampleSystemInfo,
            stats: { ...sampleSystemInfo.stats, asset_count: 9_019 },
          });
        }
        if (url === '/api/folders') return jsonResponse({ items: [] });
        return jsonResponse({}, 404);
      }),
    );
    useAppStore.setState({ authenticated: true, user: sampleAdmin, systemInfo: sampleSystemInfo });
    // The status drawer is open, so the AI queue numbers are kept live.
    const stopWatching = watchAiDashboard();
    onTestFinished(stopWatching);

    for (let processed = 25; processed <= 100; processed += 25) {
      useAppStore.getState().applyWsEvent({
        type: 'job_progress',
        job_id: 1,
        kind: 'folder_scan',
        status: 'running',
        processed,
        total: 76_825,
        message: null,
      });
    }

    await vi.advanceTimersByTimeAsync(0);
    expect(urls.filter((u) => u === '/api/system/info?compact=true')).toHaveLength(1);
    expect(urls.filter((u) => u === '/api/folders')).toHaveLength(1);
    expect(urls.filter((u) => u === '/api/admin/ai/models')).toHaveLength(1);
    expect(useAppStore.getState().systemInfo?.stats.asset_count).toBe(9_019);

    // More progress inside the throttle window coalesces into a single trailing refresh.
    useAppStore.getState().applyWsEvent({
      type: 'job_progress',
      job_id: 1,
      kind: 'folder_scan',
      status: 'running',
      processed: 125,
      total: 76_825,
      message: null,
    });
    await vi.advanceTimersByTimeAsync(1_000);
    expect(urls.filter((u) => u === '/api/system/info?compact=true')).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(4_000);
    expect(urls.filter((u) => u === '/api/system/info?compact=true')).toHaveLength(2);
  });

  it('leaves the AI queue alone while nothing shows it', async () => {
    vi.useFakeTimers();
    const urls: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        urls.push(String(input));
        return jsonResponse({}, 404);
      }),
    );
    useAppStore.setState({ authenticated: true, user: sampleAdmin, systemInfo: sampleSystemInfo });

    useAppStore.getState().applyWsEvent({
      type: 'job_progress',
      job_id: 0,
      kind: 'stage2_ai',
      status: 'running',
      processed: 1,
      total: 100,
      message: null,
    });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(urls.filter((u) => u === '/api/admin/ai/models')).toHaveLength(0);
  });
});

describe('background AI activity', () => {
  it('tracks AI batches as a steady busy flag instead of a flashing job row', async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => jsonResponse({}, 404)),
    );
    useAppStore.setState({ authenticated: true, user: sampleAdmin });

    useAppStore.getState().applyWsEvent({
      type: 'job_progress',
      job_id: 0,
      kind: 'stage2_ai',
      status: 'running',
      processed: 1,
      total: 76_373,
      message: null,
    });
    expect(useAppStore.getState().activeJobs).toEqual({});
    expect(useAppStore.getState().aiBusy).toBe(true);

    // Heartbeats with no queued jobs no longer make it flash off.
    useAppStore.getState().applyWsEvent({
      type: 'heartbeat',
      uptime_secs: 10,
      process_ram_bytes: 1,
      db_size_bytes: 1,
      active_jobs: 0,
    });
    expect(useAppStore.getState().aiBusy).toBe(true);

    await vi.advanceTimersByTimeAsync(31_000);
    expect(useAppStore.getState().aiBusy).toBe(false);
  });
});
