// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from '../src/App';
import { AssetInspector } from '../src/components/AssetInspector';
import { FeedbackHost } from '../src/components/Feedback';
import { JustifiedTimeline } from '../src/components/JustifiedTimeline';
import { Lightbox } from '../src/components/Lightbox';
import { TimelineScrubber } from '../src/components/TimelineScrubber';
import { AlbumsView } from '../src/components/views/AlbumsView';
import { TrashView } from '../src/components/views/TrashView';
import { useBatchEdits } from '../src/store/batchEdits';
import { clearProfileMemory } from '../src/lib/profileCache';
import {
  addAlbumAssets,
  removeAlbumAssets,
  purgeTrashAssets,
  restoreTrashAssets,
  setAssetsFavorite,
} from '../src/lib/api';
import { GB } from '../src/lib/format';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import type {
  AlbumDetail,
  AlbumSummary,
  AssetDetail,
  AssetSummary,
  AuthStatusResponse,
  FolderView,
  ShareableUser,
  SystemInfoResponse,
  UserPublic,
} from '../src/types/api';

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

class NoopWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  readyState = NoopWebSocket.CONNECTING;
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;
  send(): void {}
  close(): void {
    this.readyState = NoopWebSocket.CLOSED;
  }
}

const sampleAdmin: UserPublic = {
  id: 'u-admin',
  username: 'ian',
  display_name: 'Ian',
  role: 'admin',
  avatar_color: '#4a4a4a',
};

const sampleContributor: UserPublic = {
  id: 'u-contrib',
  username: 'mom',
  display_name: 'Mom',
  role: 'contributor',
  avatar_color: '#5d556b',
};

const sampleViewer: UserPublic = {
  id: 'u-viewer',
  username: 'guest',
  display_name: 'Guest',
  role: 'viewer',
  avatar_color: '#556b5d',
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
  asset_count: 2,
  created_at_ms: 1700000000000,
};

const sampleSystemInfo: SystemInfoResponse = {
  version: '0.1.0',
  platform: 'macos',
  arch: 'aarch64',
  hostname: 'MacBook.local',
  port: 38420,
  lan_urls: ['http://192.168.1.42:38420'],
  mdns_enabled: false,
  mdns_active: false,
  mdns_url: null,
  desktop_pin_lock: false,
  hardware: {
    total_ram_bytes: 32 * GB,
    cpu_cores: 12,
    recommended_vision_tier: 'tier2',
    recommended_chat_tier: 'tier3',
  },
  stats: { asset_count: 2, folder_count: 1, db_size_bytes: 65536 },
  power: { sleeping: false, display_asleep: false, session_locked: false, on_battery: false },
};

const sampleHistogram = {
  r: Array.from({ length: 256 }, (_, i) => (i * 250) % 65535),
  g: Array.from({ length: 256 }, (_, i) => (i * 180) % 65535),
  b: Array.from({ length: 256 }, (_, i) => (i * 140) % 65535),
  luma: Array.from({ length: 256 }, (_, i) => (i * 200) % 65535),
};

const rawLiveAssetSummary: AssetSummary = {
  id: 'asset-raw-live',
  folder_id: 'f-1',
  kind: 'raw_jpg_stack',
  capture_at_ms: 1763500000000,
  width: 4000,
  height: 3000,
  duration_ms: null,
  aspect_ratio: 4 / 3,
  is_favorite: false,
  deleted_at_ms: null,
  thumb_rel_path: '/api/media/asset-raw-live/thumb',
  thumb_ready: true,
  title: 'Tokyo Dusk',
  rating: 4,
  gps_lat: 35.6762,
  gps_lon: 139.6503,
  geo_city: 'Tokyo',
  geo_country: 'Japan',
  camera_model: 'X-T5',
};

const rawLiveDetail: AssetDetail = {
  summary: rawLiveAssetSummary,
  files: [
    {
      id: 'file-1',
      asset_id: 'asset-raw-live',
      folder_id: 'f-1',
      rel_path: '2026/IMG_001.RAF',
      file_role: 'raw',
      mime_type: 'image/x-fujifilm-raf',
      extension: 'raf',
      file_size: 32_000_000,
      mtime_ms: 1763500000000,
      partial_blake3: 'abc123',
      content_identifier: null,
      embedded_video_offset: null,
      embedded_video_length: null,
      is_missing: false,
    },
    {
      id: 'file-2',
      asset_id: 'asset-raw-live',
      folder_id: 'f-1',
      rel_path: '2026/IMG_001.JPG',
      file_role: 'jpeg_companion',
      mime_type: 'image/jpeg',
      extension: 'jpg',
      file_size: 4_500_000,
      mtime_ms: 1763500000000,
      partial_blake3: 'def456',
      content_identifier: null,
      embedded_video_offset: null,
      embedded_video_length: null,
      is_missing: false,
    },
  ],
  photo_meta: {
    camera_make: 'FUJIFILM',
    camera_model: 'X-T5',
    lens_model: 'XF23mmF1.4 R LM WR',
    focal_length_mm: 23,
    focal_length_35mm: 35,
    aperture_f: 2.0,
    shutter_speed_sec: 1 / 250,
    iso: 160,
    orientation: 1,
    color_space: 'sRGB',
    gps_lat: 35.6762,
    gps_lon: 139.6503,
    gps_alt_m: 40,
    geo_city: 'Tokyo',
    geo_admin1: 'Tokyo',
    geo_country: 'Japan',
    geo_country_code: 'JP',
    taken_at_ms: 1763500000000,
  },
  video_meta: null,
  overrides: {
    title: 'Tokyo Dusk',
    description: 'Sunset over Shibuya',
    capture_at_ms: 1763500000000,
    gps_lat: null,
    gps_lon: null,
    geo_city: 'Tokyo',
    geo_admin1: null,
    geo_country: 'Japan',
    geo_country_code: null,
    rating: 4,
    updated_by: 'u-admin',
    updated_at_ms: 1763500100000,
  },
  tags: [
    { tag: 'tokyo', source: 'user', state: 'active', confidence: null },
    { tag: 'cityscape', source: 'ai', state: 'active', confidence: 0.94 },
  ],
  histogram: sampleHistogram,
  album_ids: [],
  playback: {
    mode: 'image',
    direct_url: null,
    hls_url: null,
    live_video_url: '/api/media/asset-raw-live/live-video',
    has_raw: true,
    preview_url: '/api/media/asset-raw-live/preview',
    thumb_url: '/api/media/asset-raw-live/thumb',
    original_url: '/api/media/asset-raw-live/original',
  },
};

beforeEach(() => {
  vi.stubGlobal('WebSocket', NoopWebSocket as unknown as typeof WebSocket);
  useAppStore.getState().resetForTest();
  useFeedback.setState({ toasts: [], confirm: null });
});

afterEach(() => {
  useAppStore.getState().resetForTest();
  useFeedback.setState({ toasts: [], confirm: null });
  vi.unstubAllGlobals();
});

describe('Lightbox', () => {
  it('renders 3-tier RAW toggle, Live Photo pill, Histogram SVG in Info drawer, and closes on Escape', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === '/api/assets/asset-raw-live') return jsonResponse(rawLiveDetail);
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      lightboxAssetId: 'asset-raw-live',
      lightboxAssetIds: ['asset-raw-live'],
      selectedAssetId: 'asset-raw-live',
    });

    render(<Lightbox />);

    // Wait for asset detail to load and verify 3-tier RAW toggle + Live Photo pill
    const previewBtn = await screen.findByRole('button', { name: 'Preview' });
    const rawBtn = screen.getByRole('button', { name: 'RAW' });
    const livePill = screen.getByRole('button', { name: /LIVE/i });
    expect(previewBtn).toBeTruthy();
    expect(rawBtn).toBeTruthy();
    expect(livePill).toBeTruthy();

    // Verify switching to RAW keeps base preview mounted (zero flash) while loading mode=raw_demosaic overlay
    const img = screen.getByAltText('Tokyo Dusk') as HTMLImageElement;
    expect(img.getAttribute('src')).toContain('/api/media/asset-raw-live/preview');
    fireEvent.click(rawBtn);
    const rawOverlay = await screen.findByTestId('lightbox-hires-layer');
    expect(rawOverlay.getAttribute('src')).toContain(
      '/api/media/asset-raw-live/original?mode=raw_demosaic',
    );
    expect(img.getAttribute('src')).toContain('/api/media/asset-raw-live/preview');

    // Toggle Info drawer open and verify Histogram SVG mounts
    fireEvent.click(screen.getByRole('button', { name: 'Toggle info' }));
    const histogramSvg = await screen.findByRole('img', { name: 'RGB histogram' });
    expect(histogramSvg.tagName.toLowerCase()).toBe('svg');

    // First Escape closes Info drawer; second Escape closes Lightbox
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByRole('img', { name: 'RGB histogram' })).toBeNull();
    expect(useAppStore.getState().lightboxAssetId).toBe('asset-raw-live');

    fireEvent.keyDown(document, { key: 'Escape' });
    expect(useAppStore.getState().lightboxAssetId).toBeNull();
  });
});

describe('AssetInspector RBAC', () => {
  it('checks the selected companion after confirmation and preserves edits in progress', async () => {
    useAppStore.setState({ user: sampleAdmin, initialized: true, authenticated: true });
    const writes: string[] = [];
    const patches: unknown[] = [];
    const fresh = {
      ...rawLiveDetail,
      overrides: {
        ...rawLiveDetail.overrides!,
        capture_at_ms: 1750000000000,
        geo_city: 'Lima',
        geo_country: 'Peru',
        rating: 2,
      },
      playback: {
        ...rawLiveDetail.playback,
        preview_url: '/api/media/asset-raw-live/preview?rev=1',
      },
    };
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (init?.method === 'POST') {
          writes.push(url);
          return jsonResponse({ changed: true });
        }
        if (init?.method === 'PATCH') {
          patches.push(JSON.parse(String(init.body)));
          return jsonResponse(fresh);
        }
        if (url === '/api/assets/asset-raw-live') return jsonResponse(fresh);
        return jsonResponse({ items: [] });
      }),
    );
    const update = vi.fn();
    render(
      <AssetInspector
        assetId="asset-raw-live"
        initialDetail={rawLiveDetail}
        onAssetUpdated={update}
      />,
    );
    const button = screen.getByRole('button', { name: /Refresh from disk.*IMG_001.JPG/ });
    fireEvent.click(button);
    expect(useFeedback.getState().confirm?.message).toContain('IMG_001.JPG');
    await act(async () => useFeedback.getState().answer(false));
    expect(writes).toEqual([]);
    fireEvent.change(screen.getByLabelText('Override title'), {
      target: { value: 'A title I am still writing' },
    });
    fireEvent.click(button);
    await act(async () => useFeedback.getState().answer(true));
    await waitFor(() => expect(update).toHaveBeenCalledWith(fresh));
    expect(writes).toEqual(['/api/assets/asset-raw-live/files/file-2/refresh']);
    expect((screen.getByLabelText('Override title') as HTMLInputElement).value).toBe(
      'A title I am still writing',
    );
    fireEvent.click(screen.getByRole('button', { name: 'Save Overrides' }));
    await waitFor(() =>
      expect(patches).toEqual([{ title: 'A title I am still writing', clear: [] }]),
    );
  });

  it('keeps an explicit clear and a rating draft while accepting new values for other fields', () => {
    useAppStore.setState({ user: sampleAdmin, initialized: true, authenticated: true });
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => jsonResponse({ items: [] })),
    );
    const renderInfo = (detail: AssetDetail) => (
      <AssetInspector assetId={detail.summary.id} initialDetail={detail} />
    );
    const { rerender } = render(renderInfo(rawLiveDetail));
    const field = (name: string) => screen.getByLabelText('Override ' + name) as HTMLInputElement;
    fireEvent.change(field('city'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Rate 1 star' }));
    const updated = {
      ...rawLiveDetail,
      overrides: {
        ...rawLiveDetail.overrides!,
        title: 'An edit from another window',
        description: 'Train ride',
        geo_city: 'New York',
        geo_country: 'US',
        rating: 5,
      },
    };
    rerender(renderInfo(updated));
    expect(field('title').value).toBe('An edit from another window');
    expect(field('description').value).toBe('Train ride');
    expect(field('city').value).toBe('');
    expect(field('country').value).toBe('US');
    expect(screen.getByRole('button', { name: 'Rate 2 stars' }).getAttribute('aria-pressed')).toBe(
      'false',
    );
    rerender(renderInfo({ ...updated, summary: { ...updated.summary, id: 'another-photo' } }));
    expect(field('city').value).toBe('New York');
    expect(screen.getByRole('button', { name: 'Rate 5 stars' }).getAttribute('aria-pressed')).toBe(
      'true',
    );
  });

  it('disables and hides Override & Tag editing for viewer and enables it for contributor and admin', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === '/api/assets/asset-raw-live') return jsonResponse(rawLiveDetail);
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    // 1. Viewer: strictly read-only
    useAppStore.setState({ user: sampleViewer, initialized: true, authenticated: true });
    const viewerView = render(<AssetInspector assetId="asset-raw-live" />);
    const viewerTitleInput = (await screen.findByLabelText('Override title')) as HTMLInputElement;
    expect(viewerTitleInput.disabled).toBe(true);
    expect((screen.getByLabelText('Override description') as HTMLTextAreaElement).disabled).toBe(
      true,
    );
    expect(screen.queryByRole('button', { name: 'Save Overrides' })).toBeNull();
    expect(screen.queryByLabelText('Add tag')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Remove tag tokyo' })).toBeNull();
    expect(screen.queryByRole('button', { name: /Refresh from disk/ })).toBeNull();
    viewerView.unmount();

    // 2. Contributor & Admin: fully interactive
    for (const editor of [sampleContributor, sampleAdmin]) {
      useAppStore.setState({ user: editor, initialized: true, authenticated: true });
      const view = render(<AssetInspector assetId="asset-raw-live" />);
      const titleInput = (await screen.findByLabelText('Override title')) as HTMLInputElement;
      expect(titleInput.disabled).toBe(false);
      expect(screen.getByRole('button', { name: 'Save Overrides' })).toBeTruthy();
      expect(screen.getByLabelText('Add tag')).toBeTruthy();
      expect(screen.queryAllByRole('button', { name: /Refresh from disk/ })).toHaveLength(
        editor.role === 'admin' ? 2 : 0,
      );
      expect(screen.getByRole('button', { name: 'Remove tag tokyo' })).toBeTruthy();
      view.unmount();
    }
  });
});

describe('App Upload button RBAC', () => {
  it('hides Upload button for viewer and shows it for contributor and admin', async () => {
    const uploadsFolder: FolderView = {
      ...sampleFolder,
      id: 'f-uploads',
      name: 'Managed Uploads',
      is_managed_uploads: true,
    };
    const setupFetchForUser = (user: UserPublic, folders: FolderView[] = [sampleFolder]) => {
      const authStatus: AuthStatusResponse = {
        initialized: true,
        authenticated: true,
        server_gate_passed: true,
        desktop_pin_lock: false,
        user,
        profiles: null,
      };
      vi.stubGlobal(
        'fetch',
        vi.fn(async (input: RequestInfo | URL) => {
          const url = String(input);
          if (url === '/api/auth/status') return jsonResponse(authStatus);
          if (url === '/api/auth/me') {
            return jsonResponse({
              user,
              allowed_folder_ids: user.role === 'admin' ? null : ['f-1'],
            });
          }
          if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
          if (url === '/api/folders') return jsonResponse({ items: folders });
          if (url === '/api/admin/users') return jsonResponse({ items: [] });
          if (url === '/api/admin/settings') {
            return jsonResponse({
              port: 38420,
              mdns_enabled: false,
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
            });
          }
          if (url.startsWith('/api/assets/layout'))
            return jsonResponse({
              total_count: 0,
              ids: [],
              kinds: [],
              kind_names: [],
              flags: [],
              stack_counts: [],
              aspect_ratios: [],
              capture_at_ms: [],
              durations_ms: {},
              titles: {},
            });
          if (url.startsWith('/api/assets/buckets')) return jsonResponse({ buckets: [] });
          if (url.startsWith('/api/assets')) {
            return jsonResponse({ items: [], next_cursor: null, total_count: 0 });
          }
          throw new Error(`Unexpected fetch: ${url}`);
        }),
      );
    };

    // Viewer: Upload button MUST be hidden
    setupFetchForUser(sampleViewer);
    const viewerRender = render(<App />);
    await screen.findByText('Sign Out');
    expect(screen.queryByRole('button', { name: 'Upload' })).toBeNull();
    viewerRender.unmount();
    useAppStore.getState().resetForTest();

    // Contributor without the uploads folder: no Upload (uploads would be refused)
    setupFetchForUser(sampleContributor);
    const noAccessRender = render(<App />);
    await screen.findByText('Sign Out');
    expect(screen.queryByRole('button', { name: 'Upload' })).toBeNull();
    noAccessRender.unmount();
    useAppStore.getState().resetForTest();

    // Contributor given the uploads folder: Upload button MUST be visible
    setupFetchForUser(sampleContributor, [sampleFolder, uploadsFolder]);
    const contribRender = render(<App />);
    expect(await screen.findByRole('button', { name: 'Upload' })).toBeTruthy();
    contribRender.unmount();
    useAppStore.getState().resetForTest();

    // Admin: Upload button MUST be visible
    setupFetchForUser(sampleAdmin);
    const adminRender = render(<App />);
    expect(await screen.findByRole('button', { name: 'Upload' })).toBeTruthy();
    adminRender.unmount();
  });
});

describe('Sign-out feedback', () => {
  it('keeps private content hidden after a reload and returns to the PIN screen on retry', async () => {
    sessionStorage.setItem('tp.signOutPending', '1');
    try {
      const send = vi.fn(async () => new Response(null, { status: 204 }));
      vi.stubGlobal('fetch', send);
      render(<App />);
      expect((await screen.findByRole('alert')).textContent).toContain(
        'server may still have you signed in',
      );
      expect(send).not.toHaveBeenCalled();
      expect(screen.getByRole('main').classList.contains('auth-viewport')).toBe(true);
      expect(
        document.querySelector('.content-viewport, .timeline-tile, .chat-workspace'),
      ).toBeNull();
      fireEvent.click(screen.getByRole('button', { name: 'Retry sign-out' }));
      expect(await screen.findByLabelText('Server PIN')).toBeTruthy();
      expect(send).toHaveBeenCalledTimes(1);
      expect(send.mock.calls[0]).toContain('/api/auth/logout');
    } finally {
      sessionStorage.removeItem('tp.signOutPending');
    }
  });
});

describe('Trash cleanup', () => {
  it('ignores stale Trash results and stops outstanding reads on exit', async () => {
    const reads: Array<{ signal: AbortSignal; finish: (r: Response) => void }> = [];
    vi.stubGlobal(
      'fetch',
      (_url: string, init: RequestInit) =>
        new Promise<Response>((finish) => reads.push({ signal: init.signal!, finish })),
    );
    useAppStore.setState({ user: sampleAdmin, folders: [sampleFolder] });
    const view = render(<TrashView />);
    act(() => useAppStore.getState().bumpLibraryRevision());
    expect(reads[0].signal.aborted).toBe(true);
    await act(async () => reads[1].finish(jsonResponse({ items: [], total_count: 0 })));
    expect(screen.getByText('Trash is empty')).toBeTruthy();
    const stale = { ...rawLiveAssetSummary, deleted_at_ms: Date.now() };
    await act(async () => reads[0].finish(jsonResponse({ items: [stale], total_count: 1 })));
    expect(screen.getByText('Trash is empty')).toBeTruthy();
    act(() => useAppStore.getState().bumpLibraryRevision());
    view.unmount();
    expect(reads[2].signal.aborted).toBe(true);
    reads[2].finish(jsonResponse({ items: [], total_count: 0 }));
  });

  it('explains mixed cleanup by folder before acting and leaves both items alone on cancel', async () => {
    const items = [
      { ...rawLiveAssetSummary, id: 'a', deleted_at_ms: 100, allow_disk_delete: true },
      {
        ...rawLiveAssetSummary,
        id: 'b',
        deleted_at_ms: 101,
        folder_id: 'card',
        allow_disk_delete: false,
      },
    ];
    const fetch = vi.fn(async () => jsonResponse({ items, total_count: items.length }));
    vi.stubGlobal('fetch', fetch);
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      folders: [
        { ...sampleFolder, name: 'Imports' },
        { ...sampleFolder, id: 'card', name: 'Camera' },
      ],
    });
    render(<TrashView />);
    fireEvent.click(await screen.findByRole('button', { name: 'Select All' }));
    fireEvent.click(screen.getByRole('button', { name: 'Remove from Trash' }));
    const prompt = useFeedback.getState().confirm;
    expect(prompt?.title).toBe('Remove 2 items from Trash?');
    expect(prompt?.message).toContain('for 1 item in Imports will move');
    expect(prompt?.message).toContain('for 1 item in Camera will stay on disk');
    await act(async () => useFeedback.getState().answer(false));
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('button', { name: 'Restore (2)' })).toBeTruthy();
  });

  it('keeps protected originals out of cleanup and offers a separate review selection', async () => {
    const items = [
      {
        ...rawLiveAssetSummary,
        id: 'kept',
        deleted_at_ms: 100,
        allow_disk_delete: true,
        rescan_required: true,
      },
      { ...rawLiveAssetSummary, id: 'other', deleted_at_ms: 101, allow_disk_delete: true },
    ];
    let posted: unknown;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (String(input) === '/api/trash/purge') {
          posted = JSON.parse(String(init?.body));
          return jsonResponse({
            purged_count: 1,
            disk_deleted_files: 1,
            db_only_assets: 0,
            partial_errors: [],
          });
        }
        const current = posted ? items.slice(0, 1) : items;
        return jsonResponse({ items: current, total_count: current.length });
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      folders: [sampleFolder],
    });
    render(<TrashView />);
    fireEvent.click(await screen.findByRole('button', { name: 'Select protected' }));
    expect(screen.getByText('Protected')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Restore (1)' }).hasAttribute('disabled')).toBe(
      false,
    );
    expect(screen.getByRole('button', { name: 'Remove from Trash' }).hasAttribute('disabled')).toBe(
      true,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Select All' }));
    fireEvent.click(screen.getByRole('button', { name: 'Empty Trash' }));
    const confirmation = useFeedback.getState().confirm;
    expect(confirmation?.title).toBe('Remove 1 item and keep 1 protected?');
    expect(confirmation?.message).toContain('1 protected item will stay in Trash.');
    act(() => useFeedback.getState().answer(true));
    await waitFor(() =>
      expect(posted).toEqual({
        asset_ids: ['other'],
        expected: {
          other: { folder_id: sampleFolder.id, deleted_at_ms: 101, allow_disk_delete: true },
        },
      }),
    );
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'Restore (1)' }).hasAttribute('disabled')).toBe(
        false,
      ),
    );
    expect(screen.getByRole('button', { name: 'Empty Trash' }).hasAttribute('disabled')).toBe(true);
    expect(
      screen.getByText(/The file may have changed\. Restore to refresh the preview\./),
    ).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Deselect All' }));
    fireEvent.click(screen.getByRole('button', { name: 'Select protected' }));
    expect(screen.getByRole('button', { name: 'Restore (1)' }).hasAttribute('disabled')).toBe(
      false,
    );
  });

  it('uses the reviewed disk policy, warns about skipped items and keeps the warning on refresh', async () => {
    const items = [
      { ...rawLiveAssetSummary, id: 'a', deleted_at_ms: 100, allow_disk_delete: true },
      {
        ...rawLiveAssetSummary,
        id: 'b',
        deleted_at_ms: 101,
        allow_disk_delete: true,
        purge_pending: true,
      },
    ];
    let posted: unknown;
    let loads = 0;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === '/api/trash/purge') {
          posted = JSON.parse(String(init?.body));
          return jsonResponse({
            purged_count: 1,
            disk_deleted_files: 1,
            db_only_assets: 0,
            partial_errors: ['The second photo is offline.'],
          });
        }
        if (url === '/api/trash?preview=true') {
          loads++;
          const current = posted ? items.slice(1) : items;
          return jsonResponse({ items: current, total_count: current.length });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      folders: [sampleFolder],
    });
    render(<TrashView />);
    fireEvent.click(await screen.findByRole('button', { name: 'Select All' }));
    expect(screen.getByRole('button', { name: 'Restore (1)' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Empty Trash' }));
    expect(useFeedback.getState().confirm?.message).toMatch(/for 2 items .*will move/i);
    expect(useFeedback.getState().confirm?.message).toContain('can’t restore');
    act(() => useFeedback.getState().answer(true));
    await waitFor(() => expect(loads).toBeGreaterThan(1));
    expect(posted).toEqual({
      asset_ids: ['a', 'b'],
      expected: {
        a: { folder_id: sampleFolder.id, deleted_at_ms: 100, allow_disk_delete: true },
        b: { folder_id: sampleFolder.id, deleted_at_ms: 101, allow_disk_delete: true },
      },
    });
    const warning = await screen.findByRole('alert');
    expect(warning.textContent).toContain('Removed 1 of 2 items');
    expect(warning.textContent).toContain('The second photo is offline.');
    expect(useFeedback.getState().toasts).toHaveLength(0);
    expect(screen.getByRole('button', { name: 'Restore (0)' }).hasAttribute('disabled')).toBe(true);
  });

  it('holds automatic updates across chunks and never starts another write after a profile change', async () => {
    const ids = Array.from({ length: 2001 }, (_, i) => String(i));
    const fetcher = vi.fn(
      async () =>
        new Response(JSON.stringify({ asset_ids: ids.slice(0, 2000) }), {
          headers: { 'Content-Type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetcher);
    const onProgress = vi.fn(() => {
      expect(useBatchEdits.getState()).toBe(1);
      clearProfileMemory();
    });
    await expect(setAssetsFavorite(ids, true, onProgress)).rejects.toMatchObject({
      name: 'AbortError',
    });
    expect(onProgress).toHaveBeenCalledWith(2000);
    expect(fetcher).toHaveBeenCalledTimes(1);
    expect(useBatchEdits.getState()).toBe(0);
  });

  it('holds updates through album batches and keeps confirmed work when a later write times out', async () => {
    vi.useFakeTimers();
    try {
      const ids = Array.from({ length: 4001 }, (_, i) => String(i));
      const fetcher = vi
        .fn()
        .mockResolvedValueOnce(
          new Response(JSON.stringify({ added_count: 1800 }), {
            headers: { 'Content-Type': 'application/json' },
          }),
        )
        .mockImplementation(() => new Promise<Response>(() => {}));
      vi.stubGlobal('fetch', fetcher);
      const saving = addAlbumAssets('test/name', ids);
      await vi.advanceTimersByTimeAsync(1);
      expect(useBatchEdits.getState()).toBe(1);
      await vi.advanceTimersByTimeAsync(45_001);
      const result = await saving;
      expect(result.processed).toBe(2000);
      expect(result.added_count).toBe(1800);
      expect(result.failure).toContain('did not confirm');
      expect(fetcher).toHaveBeenCalledTimes(2);
      expect(fetcher.mock.calls[1][1].signal.aborted).toBe(true);
      expect(useBatchEdits.getState()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('counts confirmed album removals across chunks and rejects impossible counts', async () => {
    const send = vi.fn(async (_path: string, init: RequestInit) => {
      const ids = JSON.parse(String(init.body)).asset_ids;
      expect(init.method).toBe('DELETE');
      expect(ids.length).toBeLessThanOrEqual(2000);
      return new Response(JSON.stringify({ removed_count: ids[0] === 'bad' ? 2 : ids.length }), {
        headers: { 'Content-Type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', send);
    const ids = Array.from({ length: 2001 }, (_, i) => String(i));
    await expect(removeAlbumAssets('album', ids)).resolves.toMatchObject({
      processed: 2001,
      removed_count: 2001,
    });
    expect(send).toHaveBeenCalledTimes(2);
    await expect(removeAlbumAssets('album', ['bad'])).rejects.toThrow('Invalid album confirmation');
    expect(useBatchEdits.getState()).toBe(0);
  });

  it('keeps confirmed favorites and releases the update hold when a later write never answers', async () => {
    vi.useFakeTimers();
    try {
      const ids = Array.from({ length: 4001 }, (_, i) => String(i));
      const fetcher = vi
        .fn()
        .mockResolvedValueOnce(
          new Response(JSON.stringify({ asset_ids: ids.slice(0, 2000) }), {
            headers: { 'Content-Type': 'application/json' },
          }),
        )
        .mockImplementation(() => new Promise<Response>(() => {}));
      vi.stubGlobal('fetch', fetcher);
      const saving = setAssetsFavorite(ids, false);
      await vi.advanceTimersByTimeAsync(1);
      expect(useBatchEdits.getState()).toBe(1);
      await vi.advanceTimersByTimeAsync(45_001);
      const result = await saving;
      expect(fetcher).toHaveBeenCalledTimes(2);
      expect(fetcher.mock.calls[1][1].signal.aborted).toBe(true);
      expect(result.confirmed).toEqual(ids.slice(0, 2000));
      expect(result.failure).toContain('did not confirm');
      expect(useBatchEdits.getState()).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it('sends large favorite selections in batches and preserves receipts on interruption', async () => {
    const ids = Array.from({ length: 4100 }, (_, i) => String(i));
    const progress = vi.fn();
    const send = vi.fn(async (path: string, init: RequestInit) => {
      expect(path).toBe('/api/assets/favorites');
      expect(init.method).toBe('PATCH');
      const body = JSON.parse(String(init.body));
      expect(body.is_favorite).toBe(false);
      expect(body.asset_ids).toHaveLength(2000);
      if (body.asset_ids[0] === '2000')
        return jsonResponse({ error: { message: 'Disk full' } }, 500);
      return jsonResponse({ asset_ids: body.asset_ids });
    });
    vi.stubGlobal('fetch', send);
    const saved = await setAssetsFavorite(ids, false, progress);
    expect(send).toHaveBeenCalledTimes(2);
    expect(progress).toHaveBeenCalledWith(2000);
    expect(saved.confirmed).toEqual(ids.slice(0, 2000));
    expect(saved.failure).toContain('Disk full');
    expect(saved.failure).not.toContain('Trash');
  });

  it.each([['a', 'a'], ['unselected']])(
    'rejects an invalid favorites receipt starting with %s',
    async (...asset_ids) => {
      vi.stubGlobal(
        'fetch',
        vi.fn().mockResolvedValue(
          new Response(JSON.stringify({ asset_ids }), {
            headers: { 'Content-Type': 'application/json' },
          }),
        ),
      );
      await expect(setAssetsFavorite(['a', 'b'], true)).rejects.toThrow(
        'Invalid favorites confirmation',
      );
    },
  );

  it('stops before the next batch when the server reports interrupted cleanup', async () => {
    const items = Array.from({ length: 2001 }, (_, i) => ({
      id: String(i),
      deleted_at_ms: i,
      folder_id: 'f',
      allow_disk_delete: true,
    }));
    const partial = {
      purged_count: 7,
      disk_deleted_files: 9,
      db_only_assets: 0,
      interrupted: true,
      partial_errors: ['Cleanup stopped before it could finish.'],
    };
    const fetch = vi.fn(async () => jsonResponse(partial));
    vi.stubGlobal('fetch', fetch);
    expect(await purgeTrashAssets(items)).toEqual(partial);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('retains confirmed counts when a later request fails and does not retry', async () => {
    const items = Array.from({ length: 2001 }, (_, i) => ({
      id: String(i),
      deleted_at_ms: i,
      folder_id: 'f',
      allow_disk_delete: false,
    }));
    const calls: number[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body));
        calls.push(body.asset_ids.length);
        if (body.asset_ids.length === 1) return jsonResponse({ message: 'Trash changed' }, 409);
        return String(input).endsWith('restore')
          ? jsonResponse({ restored_count: 2000 })
          : jsonResponse({
              purged_count: 2000,
              disk_deleted_files: 0,
              db_only_assets: 2000,
              partial_errors: [],
            });
      }),
    );
    const removed = await purgeTrashAssets(items);
    expect(removed.purged_count).toBe(2000);
    expect(removed.partial_errors[0]).toMatch(/could not be confirmed/);
    const restored = await restoreTrashAssets(items.map((item) => item.id));
    expect(restored.restored_count).toBe(2000);
    expect(restored.failure).toMatch(/could not be confirmed/);
    expect(calls).toEqual([2000, 1, 2000, 1]);
  });
});

describe('TrashView RBAC', () => {
  it('hides Remove from Trash and Empty Trash for contributor and displays them for admin', async () => {
    const trashedAsset: AssetSummary = {
      ...rawLiveAssetSummary,
      id: 'asset-trashed-1',
      deleted_at_ms: Date.now() - 2 * 86_400_000,
    };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.startsWith('/api/trash')) {
          return jsonResponse({ items: [trashedAsset], total_count: 1 });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    // Contributor: sees Restore + countdown, NEVER Remove from Trash / Empty Trash
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleContributor,
      folders: [sampleFolder],
    });
    const contribView = render(<TrashView />);
    await screen.findByText(/days left/i);
    expect(screen.getByRole('button', { name: /Restore/i })).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Remove from Trash/i })).toBeNull();
    expect(screen.queryByRole('button', { name: /Empty Trash/i })).toBeNull();
    contribView.unmount();

    // Admin: sees Remove from Trash + Empty Trash
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      folders: [sampleFolder],
    });
    render(
      <>
        <FeedbackHost />
        <TrashView />
      </>,
    );
    await screen.findByText(/days left/i);
    expect(screen.getByRole('button', { name: /Remove from Trash/i })).toBeTruthy();
    expect(screen.getByRole('button', { name: /Empty Trash/i })).toBeTruthy();
  });
});

describe('AlbumsView CRUD & Share', () => {
  it('retries a failed album cover only when its thumbnail changes', async () => {
    let version = 177;
    vi.stubGlobal('fetch', async () =>
      jsonResponse({
        items: [
          {
            id: 'a',
            title: 'Park',
            asset_count: 1,
            cover_asset_id: 'pic',
            cover_thumb_v: version,
            updated_at_ms: 1700000000000,
          },
        ],
      }),
    );
    useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
    const { container } = render(<AlbumsView />);
    const cover = () => container.querySelector('.album-cover img');
    await waitFor(() => expect(cover()?.getAttribute('src')).toBe('/api/media/pic/thumb?v=177'));
    fireEvent.error(cover()!);
    expect(cover()).toBeNull();
    await act(async () => useAppStore.getState().bumpLibraryRevision());
    expect(cover()).toBeNull();
    version = 321;
    await act(async () => useAppStore.getState().bumpLibraryRevision());
    await waitFor(() => expect(cover()?.getAttribute('src')).toBe('/api/media/pic/thumb?v=321'));
  });

  it('creates an album, opens album detail, and opens Share modal cleanly', async () => {
    const albums: AlbumSummary[] = [];
    const shareableUsers: ShareableUser[] = [
      { id: 'u-viewer', display_name: 'Guest', avatar_color: '#556b5d' },
    ];

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === '/api/albums' && (!init?.method || init.method === 'GET')) {
          return jsonResponse({ items: albums });
        }
        if (url === '/api/albums' && init?.method === 'POST') {
          const body = JSON.parse(String(init.body)) as {
            title: string;
            description?: string | null;
          };
          const created: AlbumSummary = {
            id: 'alb-1',
            owner_user_id: sampleContributor.id,
            title: body.title,
            description: body.description ?? null,
            cover_asset_id: null,
            sort_order: 'capture_desc',
            asset_count: 1,
            created_at_ms: 1763500000000,
            updated_at_ms: 1763500000000,
          };
          albums.push(created);
          return jsonResponse({ album: created }, 201);
        }
        // Old servers return a full detail even when a compact grid is requested.
        if (url === '/api/albums/alb-1?compact=true' && (!init?.method || init.method === 'GET')) {
          const detail: AlbumDetail = {
            album: albums[0],
            permission: 'owner',
            assets: [rawLiveAssetSummary],
            shares: [],
          };
          return jsonResponse(detail);
        }
        if (url === '/api/users/shareable') {
          return jsonResponse({ items: shareableUsers });
        }
        if (url === '/api/albums/alb-1/shares' && init?.method === 'PUT') {
          return jsonResponse({
            shares: [
              {
                user_id: 'u-viewer',
                display_name: 'Guest',
                avatar_color: '#556b5d',
                permission: 'view',
              },
            ],
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleContributor,
    });

    const { container } = render(
      <>
        <FeedbackHost />
        <div className="content-viewport">
          <AlbumsView />
        </div>
      </>,
    );
    const viewport = container.querySelector('.content-viewport') as HTMLElement;

    // 1. Create Album
    const newAlbumBtns = await screen.findAllByRole('button', { name: /New Album/i });
    expect(newAlbumBtns[0].getAttribute('aria-haspopup')).toBe('dialog');
    fireEvent.click(newAlbumBtns[0]);
    expect(document.activeElement).toBe(screen.getByLabelText('New album title'));
    const close = screen.getByRole('button', { name: 'Close new album modal' });
    const create = screen.getByRole('button', { name: 'Create Album' });
    close.focus();
    fireEvent.keyDown(document, { key: 'Tab', shiftKey: true });
    expect(document.activeElement).toBe(create);
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(document.activeElement).toBe(close);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(document.activeElement).toBe(newAlbumBtns[0]);
    fireEvent.click(newAlbumBtns[0]);
    fireEvent.change(screen.getByLabelText('New album title'), {
      target: { value: 'Kyoto Trip' },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Create Album' }));
    });

    // 2. Open Album Detail
    const albumCard = await screen.findByRole('button', { name: /Kyoto Trip/i });
    viewport.scrollTop = 300;
    await act(async () => {
      fireEvent.click(albumCard);
    });
    expect(viewport.scrollTop).toBe(0);

    const shareBtn = await screen.findByRole('button', { name: 'Share' });
    expect(screen.getByText('Back to Albums')).toBeTruthy();

    // 3. Open Share modal and verify shareable user appears
    await act(async () => {
      fireEvent.click(shareBtn);
    });
    expect(await screen.findByRole('dialog', { name: 'Share album' })).toBeTruthy();
    expect(await screen.findByLabelText('Share with Guest')).toBeTruthy();

    await waitFor(() => {
      fireEvent.click(screen.getByLabelText('Share with Guest'));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save Shares' }));
    });
    expect(screen.queryByRole('dialog', { name: 'Share album' })).toBeNull();

    // 4. Back returns to where the album list was scrolled
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Back to Albums/i }));
    });
    expect(viewport.scrollTop).toBe(300);
  });
});

describe('JustifiedTimeline & TimelineScrubber', () => {
  it('renders justified tiles with fallback 960px width in jsdom and triggers scrubber jump', () => {
    const onJump = vi.fn();
    useAppStore.setState({ user: sampleAdmin, initialized: true, authenticated: true });

    render(
      <>
        <JustifiedTimeline assets={[rawLiveAssetSummary]} />
        <TimelineScrubber
          buckets={[{ year: 2026, month: 11, count: 142 }]}
          onJumpToMonth={onJump}
        />
      </>,
    );

    expect(screen.getByText('RAW+JPG')).toBeTruthy();
    const scrubber = screen.getByRole('slider', { name: /Timeline chronological scrubber/i });
    fireEvent.pointerMove(scrubber, { clientY: 100 });
    expect(screen.getByText('Nov 2026 · 142')).toBeTruthy();
    fireEvent.pointerUp(scrubber, { clientY: 100 });
    expect(onJump).toHaveBeenCalledWith(2026, 11);
  });

  it('lets the viewer go past the first loaded page and patches tiles changed in the viewer', async () => {
    useAppStore.setState({ user: sampleAdmin, initialized: true, authenticated: true });
    const page = (ids: string[]) =>
      ids.map((id, i) => ({
        ...rawLiveAssetSummary,
        id,
        title: `Photo ${id}`,
        capture_at_ms: rawLiveAssetSummary.capture_at_ms - i * 1000,
      }));
    const onLoadMore = vi.fn();
    const onAssetUpdated = vi.fn();
    const { rerender } = render(
      <JustifiedTimeline
        assets={page(['a', 'b'])}
        hasMore
        onLoadMore={onLoadMore}
        onAssetUpdated={onAssetUpdated}
      />,
    );

    // (The grid itself already asks for more: its few rows are all on screen.)
    const callsBeforeOpening = onLoadMore.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: 'Photo a' }));
    expect(useAppStore.getState().lightboxAssetIds).toEqual(['a', 'b']);
    // The viewer is near the end of the loaded page: the grid is asked for the next one.
    expect(onLoadMore).toHaveBeenCalledTimes(callsBeforeOpening + 1);

    rerender(
      <JustifiedTimeline
        assets={page(['a', 'b', 'c'])}
        hasMore={false}
        onLoadMore={onLoadMore}
        onAssetUpdated={onAssetUpdated}
      />,
    );
    expect(useAppStore.getState().lightboxAssetIds).toEqual(['a', 'b', 'c']);
    expect(useAppStore.getState().lightboxAssetId).toBe('a');

    const { publishAssetPatch } = await import('../src/lib/assetPatches');
    publishAssetPatch('b', { is_favorite: true });
    publishAssetPatch('not-in-grid', { title: 'x' });
    expect(onAssetUpdated).toHaveBeenCalledTimes(1);
    expect(onAssetUpdated).toHaveBeenCalledWith('b', { is_favorite: true });
    // A new favourite outside the grid is passed on (a favourites-only list adds it back).
    publishAssetPatch('not-in-grid', { is_favorite: true });
    expect(onAssetUpdated).toHaveBeenCalledTimes(2);
    act(() => useAppStore.getState().closeLightbox());
  });
});
