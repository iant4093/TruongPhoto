// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from '../src/App';
import { BackupHistory } from '../src/components/BackupHistory';
import { FeedbackHost } from '../src/components/Feedback';
import { PhotoSidebar } from '../src/components/PhotoSidebar';
import { SettingsView } from '../src/components/views/SettingsView';
import { GB, MB, formatBytes } from '../src/lib/format';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import { TrayApp } from '../src/tray/TrayApp';
import type {
  AiIndexStateView,
  AiModelsDashboardResponse,
  AppSettings,
  BackupListResponse,
  FolderView,
  SystemInfoResponse,
  TailscaleStatus,
  ThrottleStatus,
  UserPublic,
} from '../src/types/api';

const trayNative = vi.hoisted(() => ({
  listen: vi.fn(),
  isVisible: vi.fn(),
  hide: vi.fn(),
}));
vi.mock('@tauri-apps/api/webviewWindow', () => ({
  getCurrentWebviewWindow: () => trayNative,
}));

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

class MockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: MockWebSocket[] = [];

  readyState = MockWebSocket.CONNECTING;
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;

  constructor(_url: string) {
    MockWebSocket.instances.push(this);
  }

  send(): void {}
  close(): void {
    this.readyState = MockWebSocket.CLOSED;
  }

  simulateOpen(): void {
    this.readyState = MockWebSocket.OPEN;
    this.onopen?.({} as Event);
  }

  simulateMessage(payload: unknown): void {
    this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent);
  }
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

const sampleContributor: UserPublic = {
  id: 'u-contrib',
  username: 'mom',
  display_name: 'Mom',
  role: 'contributor',
  avatar_color: '#5d556b',
};

const sampleFolder: FolderView = {
  id: 'f-1',
  name: 'Family Photos',
  root_path: '/Users/ian/Pictures',
  volume_uuid: 'VOL-1',
  volume_label: 'Macintosh HD',
  is_managed_uploads: false,
  allow_disk_delete: false,
  is_offline: false,
  last_scanned_at_ms: 1700000000000,
  asset_count: 42,
  created_at_ms: 1700000000000,
};

const batteryThrottle: ThrottleStatus = {
  active: true,
  reason: 'battery',
  cpu_usage_percent: 24.5,
  on_battery: true,
};

const highCpuThrottle: ThrottleStatus = {
  active: true,
  reason: 'high_cpu',
  cpu_usage_percent: 91.2,
  on_battery: false,
};

const sampleSystemInfo: SystemInfoResponse = {
  version: '0.1.0',
  platform: 'macos',
  arch: 'aarch64',
  hostname: 'MacBook.local',
  port: 38420,
  lan_urls: ['http://192.168.1.42:38420'],
  mdns_enabled: true,
  mdns_active: true,
  mdns_url: 'http://truongphoto.local:38420',
  desktop_pin_lock: false,
  hardware: {
    total_ram_bytes: 36 * GB,
    cpu_cores: 12,
    recommended_vision_tier: 'tier3',
    recommended_chat_tier: 'tier3',
  },
  stats: { asset_count: 42, folder_count: 1, db_size_bytes: 2 * MB },
  power: { sleeping: false, display_asleep: false, session_locked: false, on_battery: true },
  throttle: batteryThrottle,
  tailscale_url: 'https://truongphoto.tailnet.ts.net',
};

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
  backup_interval_hours: 24,
  video_max_frames: 30,
  ai_tier_vision: 'tier2',
  ai_tier_chat: 'tier2',
  map_tile_mode: 'offline_pmtiles',
  map_pmtiles_dir: '/data/maps',
  pause_on_battery: true,
  cpu_throttle_percent: 80,
};

const sampleAiDashboard: AiModelsDashboardResponse = {
  ort_available: true,
  ort_ep: 'CoreML ANE',
  hardware: sampleSystemInfo.hardware,
  state: {
    active_vision_tier: 'tier2',
    staging_vision_tier: null,
    paused: false,
    idle_unload_secs: 300,
    updated_at_ms: 1700000000000,
    active_chat_tier: 'tier2',
    vlm_rerank_enabled: false,
  },
  models: [],
  queue: {
    pending_assets: 5,
    indexed_assets: 95,
    staging_remaining: 0,
  },
};

const sampleBackups: BackupListResponse = {
  items: [
    {
      filename: 'library-20261120T100000Z.db',
      includes_vectors: true,
      path: '/data/backups/library-20261120T100000Z.db',
      size_bytes: 2 * MB,
      created_at_ms: 1700000000000,
    },
    {
      filename: 'library-20261119T100000Z.db',
      path: '/data/backups/library-20261119T100000Z.db',
      size_bytes: 1_500_000,
      created_at_ms: 1699913600000,
    },
  ],
  backup_dir: '/data/backups',
  interval_hours: 24,
  keep_count: 7,
};

beforeEach(() => {
  MockWebSocket.instances = [];
  vi.stubGlobal('WebSocket', MockWebSocket as unknown as typeof WebSocket);
  useAppStore.getState().resetForTest();
  useFeedback.setState({ toasts: [], confirm: null });
});

afterEach(() => {
  useAppStore.getState().resetForTest();
  useFeedback.setState({ toasts: [], confirm: null });
  vi.unstubAllGlobals();
});

describe('TrayApp Phase 4 polish', () => {
  it('clears the tray on hide and never signs in or fetches admin data for a locked or viewer session', async () => {
    vi.stubGlobal('__TAURI_INTERNALS__', {});
    const stop = vi.fn();
    let visibility!: (event: { payload: boolean }) => void;
    let status: 'admin' | 'locked' | 'signedOut' | 'guest' = 'admin';
    trayNative.listen.mockImplementation(async (event: string, listener: typeof visibility) => {
      expect(event).toBe('tray-visibility');
      visibility = listener;
      return stop;
    });
    trayNative.isVisible.mockResolvedValue(true);
    const requests: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        requests.push(url);
        if (url === '/api/auth/status')
          return jsonResponse({
            initialized: true,
            authenticated: status === 'admin' || status === 'guest',
            desktop_pin_lock: status === 'locked',
            user: status === 'admin' ? sampleAdmin : sampleViewer,
          });
        if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
        if (url === '/api/admin/ai/models') return jsonResponse(sampleAiDashboard);
        throw new Error(`Unexpected fetch ${url}`);
      }),
    );
    const { unmount } = render(<TrayApp />);
    expect(await screen.findByText('95 indexed · 5 pending')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'QR' }));
    expect(screen.getByAltText('QR code')).toBeTruthy();
    act(() => visibility({ payload: false }));
    expect(screen.queryByText('95 indexed · 5 pending')).toBeNull();
    expect(screen.queryByAltText('QR code')).toBeNull();
    expect(screen.queryByText('https://truongphoto.tailnet.ts.net')).toBeNull();
    expect(MockWebSocket.instances[0].readyState).toBe(MockWebSocket.CLOSED);
    requests.length = 0;
    status = 'locked';
    act(() => visibility({ payload: true }));
    expect(await screen.findByText('PIN Locked')).toBeTruthy();
    expect(screen.queryByText('Assets')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Pause indexing' })).toBeNull();
    status = 'signedOut';
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(await screen.findByText('Signed out')).toBeTruthy();
    status = 'guest';
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(await screen.findByText('Assets')).toBeTruthy();
    expect(screen.getByText('Folders')).toBeTruthy();
    for (const label of ['Database', 'RAM', 'Power', 'Network Access']) {
      expect(screen.queryByText(label)).toBeNull();
    }
    expect(screen.queryByText('95 indexed · 5 pending')).toBeNull();
    expect(requests).toEqual([
      '/api/auth/status',
      '/api/auth/status',
      '/api/auth/status',
      '/api/system/info?compact=true',
    ]);
    unmount();
    expect(stop).toHaveBeenCalledTimes(1);
  });

  it('does no work while hidden and aborts a pending tray refresh when the popover closes', async () => {
    vi.stubGlobal('__TAURI_INTERNALS__', {});
    let visibility!: (event: { payload: boolean }) => void;
    trayNative.listen.mockImplementation(async (_event: string, listener: typeof visibility) => {
      visibility = listener;
      return vi.fn();
    });
    trayNative.isVisible.mockResolvedValue(false);
    const pending = vi.fn((_url: string, _init: RequestInit) => new Promise<Response>(() => {}));
    vi.stubGlobal('fetch', pending);
    await act(async () => {
      render(<TrayApp />);
    });
    expect(pending).not.toHaveBeenCalled();
    act(() => visibility({ payload: true }));
    expect(pending).toHaveBeenCalledTimes(1);
    const signal = pending.mock.calls[0][1].signal;
    expect(signal?.aborted).toBe(false);
    await act(async () => {
      visibility({ payload: false });
    });
    expect(signal?.aborted).toBe(true);
    expect(screen.queryByRole('alert')).toBeNull();
    expect(MockWebSocket.instances).toHaveLength(0);
  });

  it('keeps basic tray status and allows retry if indexing status cannot be read', async () => {
    let offline = true;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        if (input === '/api/auth/status')
          return jsonResponse({ authenticated: true, user: sampleAdmin });
        if (input === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
        if (input === '/api/admin/ai/models')
          return offline ? jsonResponse({}, 503) : jsonResponse(sampleAiDashboard);
        throw new Error('Unexpected fetch');
      }),
    );
    render(<TrayApp />);
    expect(await screen.findByText('Assets')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('Indexing status is unavailable.');
    offline = false;
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    expect(await screen.findByText('95 indexed · 5 pending')).toBeTruthy();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(MockWebSocket.instances[0].readyState).toBe(MockWebSocket.CLOSED);
  });

  it('renders Tailscale HTTPS URL, toggles inline QR img, displays Throttle badge, and toggles Pause/Resume AI', async () => {
    let aiPaused = false;
    const calls: Array<{ url: string; method: string }> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        calls.push({ url, method });

        if (url === '/api/auth/status')
          return jsonResponse({ authenticated: true, user: sampleAdmin });
        if (url === '/api/system/info?compact=true')
          return jsonResponse({
            ...sampleSystemInfo,
            lan_urls: [
              ...sampleSystemInfo.lan_urls,
              'http://192.168.2.31:38420',
              'http://192.168.2.31:38420',
            ],
          });
        if (url === '/api/admin/ai/models') {
          return jsonResponse({
            ...sampleAiDashboard,
            state: { ...sampleAiDashboard.state, paused: aiPaused },
          });
        }
        if (url === '/api/admin/ai/pause' && method === 'POST') {
          aiPaused = true;
          const next: AiIndexStateView = { ...sampleAiDashboard.state, paused: true };
          return jsonResponse(next);
        }
        if (url === '/api/admin/ai/resume' && method === 'POST') {
          aiPaused = false;
          const next: AiIndexStateView = { ...sampleAiDashboard.state, paused: false };
          return jsonResponse(next);
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    const { container } = render(<TrayApp />);

    // Tailscale HTTPS URL prioritized first with HTTPS badge + AI queue readout
    expect(await screen.findByText('https://truongphoto.tailnet.ts.net')).toBeTruthy();
    expect(screen.getByText('95 indexed · 5 pending')).toBeTruthy();

    // Throttle badge rendered from systemInfo.throttle
    expect(screen.getByText('Paused (Battery)')).toBeTruthy();

    // Toggle inline QR panel
    const qrBtn = screen.getByRole('button', { name: 'QR' });
    expect(container.querySelector('img[alt="QR code"]')).toBeNull();
    fireEvent.click(qrBtn);

    const qrImg = container.querySelector('img[alt="QR code"]') as HTMLImageElement | null;
    expect(qrImg).not.toBeNull();
    expect(qrImg?.getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent('https://truongphoto.tailnet.ts.net')}`,
    );

    // Pause -> Resume AI button
    const pauseBtn = screen.getByRole('button', { name: 'Pause indexing' });
    await act(async () => {
      fireEvent.click(pauseBtn);
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/pause' && c.method === 'POST')).toBe(true);

    const resumeBtn = await screen.findByRole('button', { name: 'Resume indexing' });
    await act(async () => {
      fireEvent.click(resumeBtn);
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/resume' && c.method === 'POST')).toBe(true);

    // Live WebSocket throttle_state_changed updates badge to Throttled (High CPU)
    const ws = MockWebSocket.instances[0];
    expect(ws).toBeTruthy();
    act(() => {
      ws.simulateOpen();
      ws.simulateMessage({ type: 'throttle_state_changed', throttle: highCpuThrottle });
    });
    // A disabled address must disappear from both actions and the already-open QR code.
    act(() => {
      ws.simulateMessage({
        type: 'tailscale_status_changed',
        status: { serve_active: false, https_url: null },
      });
    });
    expect(
      screen.queryByRole('button', { name: `Copy ${sampleSystemInfo.tailscale_url}` }),
    ).toBeNull();
    expect(screen.getByAltText('QR code').getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent(sampleSystemInfo.mdns_url!)}`,
    );
    act(() => {
      ws.simulateMessage({
        type: 'settings_changed',
        settings: { ...sampleSettings, mdns_enabled: false },
      });
    });
    expect(screen.queryByRole('button', { name: `Copy ${sampleSystemInfo.mdns_url}` })).toBeNull();
    expect(screen.getByAltText('QR code').getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent(sampleSystemInfo.lan_urls[0])}`,
    );
    act(() => {
      ws.simulateMessage({
        type: 'settings_changed',
        settings: sampleSettings,
        mdns: { active: true, url: 'http://new-name.local:38420' },
      });
    });
    expect(screen.getByAltText('QR code').getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent('http://new-name.local:38420')}`,
    );
    const last = 'http://192.168.2.31:38420';
    fireEvent.click(screen.getByRole('button', { name: `Select QR for ${last}` }));
    act(() => {
      ws.simulateMessage({
        type: 'tailscale_status_changed',
        status: { serve_active: true, https_url: 'https://other.ts.net' },
      });
    });
    expect(screen.getByRole('button', { name: 'Copy https://other.ts.net' })).toBeTruthy();
    expect(screen.getByRole('button', { name: `Copy ${last}` })).toBeTruthy();
    expect(screen.getByAltText('QR code').getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent(last)}`,
    );
    expect(screen.getByText('Throttled (High CPU)')).toBeTruthy();
  });
});

describe('Sidebar Phase 4 throttle pill', () => {
  it('displays .throttle-pill when throttleStatus.active is true and hides it when inactive', () => {
    useAppStore.setState({
      systemInfo: sampleSystemInfo,
      powerState: sampleSystemInfo.power,
      throttleStatus: batteryThrottle,
    });

    const { container } = render(<PhotoSidebar />);
    const pill = container.querySelector('.throttle-pill');
    expect(pill).not.toBeNull();
    expect(pill?.textContent).toBe('Paused · Battery');

    act(() => {
      useAppStore.getState().applyWsEvent({
        type: 'throttle_state_changed',
        throttle: highCpuThrottle,
      });
    });
    expect(container.querySelector('.throttle-pill')?.textContent).toBe('Throttled · CPU');

    act(() => {
      useAppStore.getState().applyWsEvent({
        type: 'throttle_state_changed',
        throttle: { active: false, reason: null, cpu_usage_percent: 12, on_battery: false },
      });
    });
    expect(container.querySelector('.throttle-pill')).toBeNull();
  });
});

describe('Settings shortcuts', () => {
  it('keeps the requested section in view when returning to cached Settings', async () => {
    const { bootstrap } = useAppStore.getState();
    useAppStore.setState({
      bootstrap: async () => {},
      bootstrapping: false,
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      activeNav: 'settings',
      adminSettings: sampleSettings,
      systemInfo: sampleSystemInfo,
      folders: [],
    });
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      switch (String(input)) {
        case '/api/admin/ai/models':
          return jsonResponse(sampleAiDashboard);
        case '/api/admin/settings':
          return jsonResponse(sampleSettings);
        case '/api/system/info?compact=true':
          return jsonResponse(sampleSystemInfo);
        default:
          return jsonResponse({ error: 'Unavailable in this test' }, 503);
      }
    });
    // jsdom has no layout. Simulate scrolling the containing view when a heading is targeted.
    const prototype = HTMLHeadingElement.prototype;
    const previous = Object.getOwnPropertyDescriptor(prototype, 'scrollIntoView');
    Object.defineProperty(prototype, 'scrollIntoView', {
      configurable: true,
      value(this: HTMLHeadingElement) {
        this.closest('main')!.scrollTop = 815;
      },
    });
    try {
      render(<App />);
      await act(async () => vi.dynamicImportSettled());
      expect(screen.getByText('Local AI & Models')).toBeTruthy();
      await act(async () => {
        useAppStore.getState().setActiveNav('timeline');
        await vi.dynamicImportSettled();
      });
      fireEvent.click(
        await screen.findByRole('button', { name: 'Add a watched folder in Settings' }),
      );
      expect(document.activeElement?.textContent).toBe('Watched Folders');
      expect(screen.getByRole('main').scrollTop).toBe(815);
      act(() => useAppStore.getState().setActiveNav('settings', 'ai'));
      expect(document.activeElement?.textContent).toBe('Local AI & Models');
      expect(useAppStore.getState().settingsTarget).toBeNull();
    } finally {
      if (previous) Object.defineProperty(prototype, 'scrollIntoView', previous);
      else Reflect.deleteProperty(prototype, 'scrollIntoView');
      useAppStore.setState({ bootstrap });
    }
  });
});

describe('SettingsView Phase 4 Tailscale, Backups & Throttling RBAC', () => {
  it('hides Tailscale Remote HTTPS, Backup Schedule/History, and Throttling controls for viewer and contributor', () => {
    for (const nonAdmin of [sampleViewer, sampleContributor]) {
      useAppStore.setState({
        initialized: true,
        authenticated: true,
        user: nonAdmin,
        allowedFolderIds: ['f-1'],
        folders: [sampleFolder],
        systemInfo: sampleSystemInfo,
        adminUsers: [],
        adminSettings: null,
      });

      const view = render(<SettingsView />);
      expect(screen.queryByText('Tailscale Remote HTTPS')).toBeNull();
      expect(screen.queryByText('Installed')).toBeNull();
      expect(screen.queryByLabelText('Backup Interval')).toBeNull();
      expect(screen.queryByText('Backup Snapshot History')).toBeNull();
      expect(screen.queryByText('Power & Thermal Throttling')).toBeNull();
      expect(screen.queryByLabelText('Pause Indexing on Battery')).toBeNull();
      expect(screen.queryByLabelText('CPU Throttle Threshold (%)')).toBeNull();
      expect(screen.queryByAltText('Remote access QR code')).toBeNull();
      view.unmount();
    }
  });

  it('distinguishes a failed read, a missing backup drive and an empty snapshot list', async () => {
    const responses = vi
      .fn()
      .mockRejectedValueOnce(new Error('Drive offline'))
      .mockResolvedValueOnce(jsonResponse({ ...sampleBackups, items: [], directory_missing: true }))
      .mockResolvedValueOnce(jsonResponse({ ...sampleBackups, items: [] }));
    vi.stubGlobal('fetch', responses);
    render(<BackupHistory />);
    expect((await screen.findByRole('alert')).textContent).toContain('Drive offline');
    expect(screen.queryByText(/No backup snapshots/)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Retry backup history' }));
    expect(await screen.findByText(/Backup folder not found/)).toBeTruthy();
    expect(screen.getByText(sampleBackups.backup_dir)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Refresh backup history' }));
    expect(await screen.findByText('No backup snapshots found yet.')).toBeTruthy();
    expect(responses).toHaveBeenCalledTimes(3);
  });

  it('renders Tailscale Remote HTTPS card, remediation, QR code, Backup Schedule + history table, and Throttling controls for admin', async () => {
    let delayInfo = false;
    let finishInfo!: () => void;
    let tailscaleState: TailscaleStatus = {
      installed: true,
      running: true,
      logged_in: true,
      cli_path: '/Applications/Tailscale.app/Contents/MacOS/Tailscale',
      magic_dns_name: 'truongphoto.tailnet.ts.net',
      https_certs_enabled: true,
      serve_active: false,
      https_url: null,
      remediation: 'Click Enable Tailscale HTTPS to expose encrypted remote access.',
      last_error: null,
    };
    let currentSettings: AppSettings = { ...sampleSettings };
    const calls: Array<{ url: string; method: string; body?: unknown }> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ url, method, body });

        if (url === '/api/admin/ai/models') return jsonResponse(sampleAiDashboard);
        if (url === '/api/map/config') {
          return jsonResponse({
            tile_mode: 'offline_pmtiles',
            available_pmtiles: [],
            pmtiles_url: null,
            online_style_url: 'https://tiles.openfreemap.org/styles/dark',
            total_geotagged: 0,
          });
        }
        if (url === '/api/admin/tailscale/status' && method === 'GET') {
          return jsonResponse(tailscaleState);
        }
        if (url === '/api/admin/tailscale/enable' && method === 'POST') {
          tailscaleState = {
            ...tailscaleState,
            serve_active: true,
            https_url: 'https://truongphoto.tailnet.ts.net',
            remediation: null,
          };
          return jsonResponse(tailscaleState);
        }
        if (url === '/api/admin/tailscale/disable' && method === 'POST') {
          tailscaleState = {
            ...tailscaleState,
            serve_active: false,
            https_url: null,
            remediation: null,
          };
          return jsonResponse(tailscaleState);
        }
        if (url === '/api/admin/backups' && method === 'GET') {
          return jsonResponse(sampleBackups);
        }
        if (url === '/api/admin/settings' && method === 'PATCH') {
          currentSettings = { ...currentSettings, ...(body as Partial<AppSettings>) };
          return jsonResponse(currentSettings);
        }
        if (url === '/api/admin/settings' && method === 'GET') {
          return jsonResponse(currentSettings);
        }
        if (url === '/api/admin/users' && method === 'GET') {
          return jsonResponse({ items: [] });
        }
        if (url === '/api/system/info?compact=true' && method === 'GET') {
          const snapshot = jsonResponse({
            ...sampleSystemInfo,
            tailscale_url: tailscaleState.serve_active ? tailscaleState.https_url : null,
          });
          if (delayInfo)
            await new Promise<void>((resolve) => {
              finishInfo = resolve;
            });
          return snapshot;
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      allowedFolderIds: null,
      folders: [sampleFolder],
      systemInfo: sampleSystemInfo, // The fresh status can disagree with the startup snapshot.
      adminUsers: [],
      adminSettings: currentSettings,
    });

    const { container } = render(
      <>
        <FeedbackHost />
        <SettingsView />
      </>,
    );

    // Tailscale status pills + remediation callout + QR image
    expect(await screen.findByText('Tailscale Remote HTTPS')).toBeTruthy();
    expect(await screen.findByText('Installed')).toBeTruthy();
    expect(screen.getByText('Logged In')).toBeTruthy();
    expect(screen.getByText('MagicDNS')).toBeTruthy();
    expect(screen.getByText('HTTPS Certs')).toBeTruthy();
    expect(
      screen.getByText('Click Enable Tailscale HTTPS to expose encrypted remote access.'),
    ).toBeTruthy();

    const qrImgBefore = screen.getByAltText('Remote access QR code') as HTMLImageElement;
    expect(qrImgBefore.getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent('http://truongphoto.local:38420')}`,
    );

    // Enable Tailscale HTTPS -> switches button to Disable and updates QR code URL
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Enable Tailscale HTTPS' }));
    });
    expect(calls.some((c) => c.url === '/api/admin/tailscale/enable' && c.method === 'POST')).toBe(
      true,
    );
    expect(await screen.findByRole('button', { name: 'Disable Tailscale HTTPS' })).toBeTruthy();
    expect(
      (screen.getByAltText('Remote access QR code') as HTMLImageElement).getAttribute('src'),
    ).toBe(`/api/system/qr?url=${encodeURIComponent('https://truongphoto.tailnet.ts.net')}`);

    // Disable Tailscale HTTPS
    // A refresh which started before disabling HTTPS must not restore the old link.
    delayInfo = true;
    const pending = useAppStore.getState().refreshSystemInfo();
    delayInfo = false;
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Disable Tailscale HTTPS' }));
    });
    expect(calls.some((c) => c.url === '/api/admin/tailscale/disable' && c.method === 'POST')).toBe(
      true,
    );
    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Enable Tailscale HTTPS' })).toBeTruthy();
    });

    act(() => {
      useAppStore.getState().applyWsEvent({
        type: 'settings_changed',
        settings: { ...currentSettings, mdns_enabled: false },
        mdns: { active: false, url: null },
      });
    });
    await act(async () => {
      finishInfo();
      await pending;
    });
    expect(useAppStore.getState().systemInfo?.tailscale_url).toBeNull();
    expect(useAppStore.getState().systemInfo?.mdns_url).toBeNull();
    expect(screen.getByAltText('Remote access QR code').getAttribute('src')).toBe(
      `/api/system/qr?url=${encodeURIComponent(sampleSystemInfo.lan_urls[0])}`,
    );

    // A disconnected backup drive must not be touched by opening Settings.
    expect(calls.some((call) => call.url === '/api/admin/backups')).toBe(false);
    fireEvent.click(screen.getByRole('button', { name: /Show Advanced Storage/ }));
    await screen.findByText('library-20261120T100000Z.db');
    const table = container.querySelector('.backup-table') as HTMLElement;
    expect(table).not.toBeNull();
    expect(within(table).getByText('library-20261120T100000Z.db')).toBeTruthy();
    expect(within(table).getByText('Includes analysis')).toBeTruthy();
    expect(within(table).getByText('Database only')).toBeTruthy();
    expect(within(table).getByText(formatBytes(2 * MB))).toBeTruthy();
    expect(within(table).getByText('library-20261119T100000Z.db')).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole('combobox', { name: 'Backup Interval' }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'Weekly (168h)' }));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/settings' &&
          c.method === 'PATCH' &&
          (c.body as { backup_interval_hours?: number })?.backup_interval_hours === 168,
      ),
    ).toBe(true);

    const now = screen.getByRole('button', { name: 'Back Up Library Now' }) as HTMLButtonElement;
    expect(now.disabled).toBe(false);
    fireEvent.change(screen.getByLabelText('Keep Backups'), { target: { value: '1e2' } });
    expect(now.disabled).toBe(true);
    expect(screen.getByText(/Save storage settings before backing up/)).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save Storage Settings' }));
    });
    await waitFor(() => expect(now.disabled).toBe(false));
    const saveStorage = calls.find(
      (c) =>
        c.method === 'PATCH' &&
        (c.body as { backup_keep_count?: number })?.backup_keep_count === 100,
    );
    expect(saveStorage).toBeTruthy();
    expect(saveStorage?.body).not.toHaveProperty('backup_interval_hours');

    // Power & Thermal Throttling controls
    expect(screen.getByText('Power & Thermal Throttling')).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByLabelText(/Pause Indexing on Battery/i));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/settings' &&
          c.method === 'PATCH' &&
          (c.body as { pause_on_battery?: boolean })?.pause_on_battery === false,
      ),
    ).toBe(true);

    const cpuInput = screen.getByLabelText('CPU Throttle Threshold (%)');
    fireEvent.change(cpuInput, { target: { value: '65' } });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Apply Threshold' }));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/settings' &&
          c.method === 'PATCH' &&
          (c.body as { cpu_throttle_percent?: number })?.cpu_throttle_percent === 65,
      ),
    ).toBe(true);
  });
});
