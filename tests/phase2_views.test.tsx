// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from '../src/App';
import { AiModelsPanel } from '../src/components/AiModelsPanel';
import { FeedbackHost } from '../src/components/Feedback';
import { Lightbox } from '../src/components/Lightbox';
import { SearchResultsView } from '../src/components/SearchResultsView';
import { VideoPlayer } from '../src/components/VideoPlayer';
import { MergeSuggestionsPanel } from '../src/components/views/MergeSuggestionsPanel';
import { PeopleView } from '../src/components/views/PeopleView';
import { SettingsView } from '../src/components/views/SettingsView';
import { groupSuggestions } from '../src/lib/peopleMatches';
import { GB, MB } from '../src/lib/format';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import type {
  AiIndexStateView,
  AiModelsDashboardResponse,
  AssetDetail,
  AssetSummary,
  AuthStatusResponse,
  FolderView,
  PersonSummary,
  SearchResponse,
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
    total_ram_bytes: 36 * GB,
    cpu_cores: 12,
    recommended_vision_tier: 'tier3',
    recommended_chat_tier: 'tier3',
  },
  stats: { asset_count: 2, folder_count: 1, db_size_bytes: 65536 },
  power: { sleeping: false, display_asleep: false, session_locked: false, on_battery: false },
};

const videoAsset: AssetSummary = {
  id: 'asset-vid-24',
  folder_id: 'f-1',
  kind: 'video',
  capture_at_ms: 1763500000000,
  width: 1920,
  height: 1080,
  duration_ms: 62000,
  aspect_ratio: 16 / 9,
  is_favorite: true,
  deleted_at_ms: null,
  thumb_rel_path: null,
  thumb_ready: true,
  title: 'Beach Sunset Clip',
  rating: 5,
  gps_lat: null,
  gps_lon: null,
  geo_city: 'Malibu',
  geo_country: 'USA',
  camera_model: 'iPhone 16 Pro',
};

const ocrPhotoAsset: AssetSummary = {
  id: 'asset-ocr-1',
  folder_id: 'f-1',
  kind: 'photo',
  capture_at_ms: 1763400000000,
  width: 3000,
  height: 4000,
  duration_ms: null,
  aspect_ratio: 3 / 4,
  is_favorite: false,
  deleted_at_ms: null,
  thumb_rel_path: null,
  thumb_ready: true,
  title: 'Coffee Receipt',
  rating: null,
  gps_lat: null,
  gps_lon: null,
  geo_city: 'Seattle',
  geo_country: 'USA',
  camera_model: 'X-T5',
};

const sampleSearchResponse: SearchResponse = {
  items: [
    {
      asset: videoAsset,
      score: 0.89,
      timestamp_sec: 24,
      match_reasons: ['Semantic 89%', 'Tag: sunset'],
      ocr_snippet: null,
    },
    {
      asset: ocrPhotoAsset,
      score: 0.82,
      timestamp_sec: null,
      match_reasons: ['OCR: RECEIPT'],
      ocr_snippet: 'BLUE BOTTLE COFFEE TOTAL $6.50',
    },
  ],
  total_count: 2,
  planner_mode: 'exact_simd',
  elapsed_ms: 4,
};

const samplePeople: PersonSummary[] = [
  {
    id: 'p-alice',
    name: 'Alice',
    is_hidden: false,
    is_pinned: true,
    cover_face_id: 'face-1',
    face_count: 14,
    created_at_ms: 1700000000000,
    updated_at_ms: 1700000000000,
  },
  {
    id: 'p-unnamed',
    name: null,
    is_hidden: false,
    is_pinned: false,
    cover_face_id: null,
    face_count: 3,
    created_at_ms: 1700000000000,
    updated_at_ms: 1700000000000,
  },
];

const sampleAiDashboard: AiModelsDashboardResponse = {
  ort_available: true,
  ort_ep: 'CoreML ANE',
  hardware: {
    total_ram_bytes: 36 * GB,
    cpu_cores: 12,
    recommended_vision_tier: 'tier3',
    recommended_chat_tier: 'tier3',
  },
  state: {
    active_vision_tier: 'tier2',
    staging_vision_tier: null,
    paused: false,
    idle_unload_secs: 300,
    updated_at_ms: 1700000000000,
  },
  models: [
    {
      id: 'siglip2-base',
      name: 'SigLIP2 Base',
      role: 'vision_tier1',
      license: 'Apache-2.0',
      hf_repo: 'onnx-community/siglip2-base-patch16-224-ONNX',
      tier: 'tier1',
      approx_bytes: 400 * MB,
      status: 'not_installed',
      bytes_total: 400 * MB,
      bytes_downloaded: 0,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'siglip2-large',
      name: 'SigLIP2 Large',
      role: 'vision_tier2',
      license: 'Apache-2.0',
      hf_repo: 'onnx-community/siglip2-large-patch16-256-ONNX',
      tier: 'tier2',
      approx_bytes: 1200 * MB,
      status: 'installed',
      bytes_total: 1200 * MB,
      bytes_downloaded: 1200 * MB,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'siglip2-so400m',
      name: 'SigLIP2 SO400M',
      role: 'vision_tier3',
      license: 'Apache-2.0',
      hf_repo: 'onnx-community/siglip2-so400m-patch14-384-ONNX',
      tier: 'tier3',
      approx_bytes: 1800 * MB,
      status: 'not_installed',
      bytes_total: 1800 * MB,
      bytes_downloaded: 0,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'yunet',
      name: 'YuNet Face Detector',
      role: 'face_det',
      license: 'MIT',
      hf_repo: 'opencv/face_detection_yunet',
      tier: null,
      approx_bytes: 230_000,
      status: 'installed',
      bytes_total: 230_000,
      bytes_downloaded: 230_000,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'auraface-v1',
      name: 'AuraFace v1',
      role: 'face_rec',
      license: 'Apache-2.0',
      hf_repo: 'fal/AuraFace-v1',
      tier: null,
      approx_bytes: 260 * MB,
      status: 'downloading',
      bytes_total: 260 * MB,
      bytes_downloaded: 130 * MB,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'pp-ocrv6-det',
      name: 'PP-OCRv6 Detection',
      role: 'ocr_det',
      license: 'Apache-2.0',
      hf_repo: 'PaddlePaddle/PP-OCRv6_small_det_onnx',
      tier: null,
      approx_bytes: 5 * MB,
      status: 'not_installed',
      bytes_total: 5 * MB,
      bytes_downloaded: 0,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
    {
      id: 'pp-ocrv6-rec',
      name: 'PP-OCRv6 Recognition',
      role: 'ocr_rec',
      license: 'Apache-2.0',
      hf_repo: 'PaddlePaddle/PP-OCRv6_small_rec_onnx',
      tier: null,
      approx_bytes: 12 * MB,
      status: 'not_installed',
      bytes_total: 12 * MB,
      bytes_downloaded: 0,
      error_message: null,
      updated_at_ms: 1700000000000,
    },
  ],
  queue: {
    pending_assets: 5,
    indexed_assets: 95,
    staging_remaining: 0,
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

describe('SearchResultsView & SearchFilterBar', () => {
  it('renders planner telemetry pill, semantic/OCR badges, video timestamp badge, and opens Lightbox at timestampSec = 24', async () => {
    const searchCalls: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === '/api/people' || url.startsWith('/api/people?'))
          return jsonResponse({ items: samplePeople });
        if (url === '/api/search') {
          searchCalls.push(JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>);
          return jsonResponse(sampleSearchResponse);
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      searchActive: true,
      searchQuery: 'sunset',
      searchResponse: sampleSearchResponse,
    });

    render(<SearchResultsView />);

    expect(screen.getByTestId('search-telemetry-pill').textContent).toBe(
      '2 results · Exact SIMD · 4 ms',
    );
    expect(screen.getByText('Semantic 89%')).toBeTruthy();
    expect(screen.getByText('OCR: RECEIPT')).toBeTruthy();
    expect(screen.getByText('BLUE BOTTLE COFFEE TOTAL $6.50')).toBeTruthy();
    expect(screen.getByText('0:24')).toBeTruthy();

    // Clicking the video hit opens Lightbox with initialTimestampSec = 24
    fireEvent.click(screen.getByRole('button', { name: /Open Beach Sunset Clip/i }));
    expect(useAppStore.getState().lightboxAssetId).toBe('asset-vid-24');
    expect(useAppStore.getState().lightboxAssetIds).toEqual(['asset-vid-24', 'asset-ocr-1']);
    expect(useAppStore.getState().lightboxInitialTimestampSec).toBe(24);

    // Switching mode to Semantic and toggling Favorites only triggers runSearch
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Semantic' }));
    });
    expect(searchCalls[0]?.mode).toBe('semantic');

    fireEvent.click(screen.getByRole('button', { name: 'Filters' }));
    await act(async () => {
      fireEvent.click(screen.getByLabelText('Favorites only'));
    });
    expect(searchCalls[1]?.favorite).toBe(true);

    fireEvent.click(screen.getByRole('button', { name: /Clear Search/i }));
    expect(useAppStore.getState().searchActive).toBe(false);
    expect(useAppStore.getState().searchResponse).toBeNull();
  });

  it('lets a search include either face, exclude someone, and abandon changes', async () => {
    const calls: Array<Record<string, unknown>> = [];
    const people = [
      ...samplePeople,
      { ...samplePeople[0], id: 'p-second', name: 'Alice', face_count: 9 },
    ];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (String(input).startsWith('/api/people')) return jsonResponse({ items: people });
        if (String(input) === '/api/search') {
          calls.push(JSON.parse(String(init?.body)));
          return jsonResponse(sampleSearchResponse);
        }
        throw new Error('Unexpected request');
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      searchActive: true,
      searchQuery: 'draft',
      searchResponse: sampleSearchResponse,
      searchRequest: { query: 'beach', has_people: false },
    });
    render(<SearchResultsView />);
    const button = (name: string) => screen.getByRole('button', { name });
    fireEvent.click(button('Filters'));
    const opener = button('Choose people');
    fireEvent.click(opener);
    await screen.findByRole('button', { name: 'Include Alice, 14 faces' });
    fireEvent.click(button('Include Alice, 14 faces'));
    fireEvent.click(button('Include Unnamed, 3 faces'));
    fireEvent.click(button('Include Alice, 9 faces'));
    fireEvent.click(button('Exclude Alice, 9 faces'));
    expect(button('Include Alice, 9 faces').getAttribute('aria-pressed')).toBe('false');
    fireEvent.click(button('Match any'));
    fireEvent.click(button('Selected (3)'));
    expect(button('Exclude Alice, 9 faces').getAttribute('aria-pressed')).toBe('true');
    expect(calls).toHaveLength(0);
    await act(async () => {
      fireEvent.click(button('Apply'));
    });
    expect(calls[0]).toMatchObject({
      query: 'beach',
      person_ids: ['p-alice', 'p-unnamed'],
      exclude_person_ids: ['p-second'],
      match_any_person: true,
      has_people: null,
    });
    expect(useAppStore.getState().searchQuery).toBe('draft');
    expect(document.activeElement).toBe(opener);
    expect(button('Remove People · Any of 2')).toBeTruthy();
    expect(button('Remove Exclude people · 1')).toBeTruthy();
    fireEvent.click(opener);
    fireEvent.click(button('Match all'));
    fireEvent.click(button('Cancel'));
    expect(calls).toHaveLength(1);
    expect(button('Remove People · Any of 2')).toBeTruthy();
    await act(async () => {
      fireEvent.click(button('Remove People · Any of 2'));
    });
    expect(calls[1]).toMatchObject({
      person_ids: null,
      match_any_person: false,
      exclude_person_ids: ['p-second'],
    });
  });

  it('pages through portraits, retries the same page and batches missing selections', async () => {
    const people = Array.from({ length: 52 }, (_, i) => ({
      ...samplePeople[0],
      id: 'id' + i,
      name: 'Profile ' + i,
    }));
    const cursors: Array<string | null> = [];
    const batches: string[] = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const params = new URL(String(input), 'http://localhost').searchParams;
        const ids = params.get('ids');
        if (ids) {
          batches.push(ids);
          return jsonResponse({ items: people.filter((p) => ids.split(',').includes(p.id)) });
        }
        const cursor = params.get('cursor');
        cursors.push(cursor);
        if (cursor && cursors.length === 2)
          return jsonResponse({ error: { message: 'Interrupted' } }, 503);
        return jsonResponse(
          cursor
            ? { items: people.slice(48) }
            : { items: people.slice(0, 48), next_cursor: 'page-two' },
        );
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      searchActive: true,
      searchResponse: sampleSearchResponse,
      searchRequest: { query: 'garden', person_ids: ['id50', 'id51'] },
    });
    render(<SearchResultsView />);
    const button = (name: string) => screen.getByRole('button', { name });
    fireEvent.click(button('Filters'));
    fireEvent.click(button('Choose people'));
    await screen.findByRole('button', { name: 'More people' });
    fireEvent.click(button('Selected (2)'));
    expect(await screen.findByText('Profile 51')).toBeTruthy();
    expect(batches).toEqual(['id50,id51']);
    fireEvent.click(button('All people'));
    fireEvent.click(button('Include Profile 0, 14 faces'));
    fireEvent.click(button('More people'));
    fireEvent.click(await screen.findByRole('button', { name: 'Retry people' }));
    await screen.findByText('Profile 51');
    expect(screen.queryByText('Profile 0')).toBeNull();
    expect(button('Include Profile 50, 14 faces').getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(button('Previous'));
    expect(button('Include Profile 0, 14 faces').getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(button('More people'));
    expect(screen.getByText('Profile 51')).toBeTruthy();
    expect(cursors).toEqual([null, 'page-two', 'page-two']);
  });

  it('loads people on demand, preserves precise dates and removes saved filters without replacing a draft', async () => {
    const calls: Array<Record<string, unknown>> = [];
    let lookups = 0;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        if (String(input).startsWith('/api/people')) {
          lookups++;
          return jsonResponse({ items: samplePeople });
        }
        if (String(input) === '/api/search') {
          calls.push(JSON.parse(String(init?.body)));
          return jsonResponse(sampleSearchResponse);
        }
        throw new Error('Unexpected request');
      }),
    );
    const from = Date.parse('2026-05-06T19:20:30Z');
    const to = Date.parse('2026-05-06T20:01:02Z');
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      searchActive: true,
      searchQuery: 'my next query',
      searchResponse: sampleSearchResponse,
      searchRequest: {
        query: 'beach',
        date_from_ms: from,
        date_to_ms: to,
        has_people: false,
        person_ids: ['private-id', 'private-id-2'],
        match_any_person: true,
        favorite: true,
      },
    });
    render(<SearchResultsView />);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(lookups).toBe(0);
    expect(screen.queryByText(/private-id/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Remove People · Any of 2' })).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Remove Without faces' }));
    });
    expect(calls[0]).toMatchObject({
      query: 'beach',
      has_people: null,
      date_from_ms: from,
      date_to_ms: to,
    });
    expect(useAppStore.getState().searchQuery).toBe('my next query');
    const toggle = screen.getByRole('button', { name: 'Filters' });
    expect(document.activeElement).toBe(toggle);
    fireEvent.click(toggle);
    expect(lookups).toBe(0);
    const choose = screen.getByRole('button', { name: 'Choose people' });
    fireEvent.click(choose);
    await waitFor(() => expect(lookups).toBeGreaterThan(0));
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(document.activeElement).toBe(choose);
    expect(calls).toHaveLength(1);
    fireEvent.change(screen.getByLabelText('Camera'), { target: { value: 'X-T5' } });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Apply filters' }));
    });
    expect(calls[1]).toMatchObject({
      query: 'beach',
      camera_model: 'X-T5',
      date_from_ms: from,
      date_to_ms: to,
    });
    expect(screen.queryByLabelText('Camera')).toBeNull();
    expect(document.activeElement).toBe(toggle);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Clear filters' }));
    });
    expect(calls[2]).toMatchObject({
      query: 'beach',
      camera_model: null,
      favorite: null,
      date_from_ms: null,
      date_to_ms: null,
      person_ids: null,
      match_any_person: false,
    });
    expect(screen.queryByRole('group', { name: 'Applied filters' })).toBeNull();
    expect(useAppStore.getState().searchQuery).toBe('my next query');
  });

  it('wires App Omnibar Enter/Clear and passes lightboxInitialTimestampSec to VideoPlayer', async () => {
    const videoDetail: AssetDetail = {
      summary: videoAsset,
      files: [],
      photo_meta: null,
      video_meta: {
        duration_ms: 62000,
        video_codec: 'h264',
        audio_codec: 'aac',
        fps: 30,
        bitrate_bps: 4_000_000,
        bit_depth: 8,
        color_transfer: null,
        color_primaries: null,
        is_hdr: false,
        rotation: 0,
        gps_lat: null,
        gps_lon: null,
        geo_city: null,
        geo_admin1: null,
        geo_country: null,
        geo_country_code: null,
        taken_at_ms: 1763500000000,
      },
      overrides: null,
      tags: [],
      histogram: null,
      album_ids: [],
      playback: {
        mode: 'direct',
        direct_url: '/api/media/asset-vid-24/original',
        hls_url: null,
        live_video_url: null,
        has_raw: false,
        preview_url: '/api/media/asset-vid-24/preview',
        thumb_url: '/api/media/asset-vid-24/thumb',
        original_url: '/api/media/asset-vid-24/original',
      },
    };

    const authStatus: AuthStatusResponse = {
      initialized: true,
      authenticated: true,
      server_gate_passed: true,
      desktop_pin_lock: false,
      user: sampleAdmin,
      profiles: null,
    };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === '/api/auth/status') return jsonResponse(authStatus);
        if (url === '/api/auth/me')
          return jsonResponse({ user: sampleAdmin, allowed_folder_ids: null });
        if (url === '/api/system/info?compact=true') return jsonResponse(sampleSystemInfo);
        if (url === '/api/folders') return jsonResponse({ items: [sampleFolder] });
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
        if (url.startsWith('/api/assets/buckets')) return jsonResponse({ buckets: [] });
        if (url.startsWith('/api/assets/asset-vid-24')) return jsonResponse(videoDetail);
        if (url.startsWith('/api/assets')) {
          return jsonResponse({ items: [], next_cursor: null, total_count: 0 });
        }
        if (url === '/api/people' || url.startsWith('/api/people?'))
          return jsonResponse({ items: samplePeople });
        if (url === '/api/search') return jsonResponse(sampleSearchResponse);
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    const { container, unmount } = render(<App />);
    const input = await screen.findByPlaceholderText('Search library…');
    fireEvent.change(input, { target: { value: 'sunset' } });
    await act(async () => {
      fireEvent.submit(input.closest('form')!);
    });

    expect(await screen.findByTestId('search-telemetry-pill')).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Open Beach Sunset Clip/i }));
    });

    await waitFor(() => {
      expect(container.querySelector('video')).not.toBeNull();
    });
    const videoEl = container.querySelector('video')!;
    videoEl.dispatchEvent(new Event('loadedmetadata'));
    expect(videoEl.currentTime).toBe(24);

    // Close lightbox and exit search via Escape
    useAppStore.getState().closeLightbox();
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(useAppStore.getState().searchActive).toBe(false);
    unmount();

    // Lightbox standalone check: verify Lightbox passes initialTimestampSec
    useAppStore.getState().openLightbox('asset-vid-24', ['asset-vid-24'], 12);
    const lb = render(<Lightbox />);
    await waitFor(() => {
      expect(lb.container.querySelector('video')).not.toBeNull();
    });
    const standaloneVideo = lb.container.querySelector('video')!;
    standaloneVideo.dispatchEvent(new Event('loadedmetadata'));
    expect(standaloneVideo.currentTime).toBe(12);
    lb.unmount();
  });
});

describe('PeopleView RBAC & Interactions', () => {
  it('hides Admin controls (Rename, Merge People, Run Face Clustering) for viewer and contributor', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === '/api/people' || url.startsWith('/api/people?'))
          return jsonResponse({ items: samplePeople });
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );

    for (const nonAdmin of [sampleViewer, sampleContributor]) {
      useAppStore.setState({ initialized: true, authenticated: true, user: nonAdmin });
      const view = render(<PeopleView />);
      await screen.findByText('Alice');
      expect(screen.getByText('14 faces')).toBeTruthy();
      expect(screen.queryByText('Unnamed')).toBeNull();
      fireEvent.click(screen.getByRole('button', { name: 'Discover' }));
      expect(await screen.findByText('Unnamed')).toBeTruthy();
      expect(screen.queryByRole('button', { name: 'Hidden' })).toBeNull();
      expect(screen.queryByRole('button', { name: /Rename/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Merge People/i })).toBeNull();
      expect(screen.queryByRole('button', { name: /Run Face Clustering/i })).toBeNull();
      expect(screen.queryByRole('button', { name: 'More people options' })).toBeNull();
      view.unmount();
    }
  });

  it('starts Discover with recurring people and reveals single-stack profiles on demand', async () => {
    const one = { ...samplePeople[1], id: 'one', face_count: 6 };
    const recurring = { ...samplePeople[1], id: 'multi', face_count: 4 };
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const section = new URL(String(input), 'http://localhost').searchParams.get('section');
        if (section === 'recurring')
          return jsonResponse({ items: [recurring], small_count: 2, total_count: 1 });
        if (section === 'discover')
          return jsonResponse({ items: [recurring, one], small_count: 2, total_count: 2 });
        return jsonResponse({ items: [samplePeople[0]], small_count: 2 });
      }),
    );
    useAppStore.setState({ initialized: true, authenticated: true, user: sampleViewer });
    const view = render(<PeopleView />);
    await screen.findByText('Alice');
    fireEvent.click(screen.getByRole('button', { name: 'Discover' }));
    expect(await screen.findByText('4 faces')).toBeTruthy();
    expect(screen.queryByText('6 faces')).toBeNull();
    fireEvent.click(screen.getByRole('checkbox', { name: /Include groups from just one photo/ }));
    expect(await screen.findByText('6 faces')).toBeTruthy();
    view.unmount();
  });

  it('tucks unnamed two-face groups behind "Show small groups" for admin', async () => {
    const smallGroup: PersonSummary = {
      ...samplePeople[1],
      id: 'p-small',
      face_count: 2,
    };
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.startsWith('/api/people/merge-suggestions')) {
          return jsonResponse({ items: [] });
        }
        if (url.startsWith('/api/people')) {
          return jsonResponse({ items: [...samplePeople, smallGroup] });
        }
        return jsonResponse({});
      }),
    );
    useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
    const view = render(<PeopleView />);
    await screen.findByText('Alice');
    expect(screen.queryByText('3 faces')).toBeNull();
    expect(screen.queryByText('2 faces')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Discover' }));
    expect(await screen.findByText('3 faces')).toBeTruthy();
    expect(await screen.findByText('2 faces')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'People' }));
    await screen.findByText('Alice');

    fireEvent.click(screen.getByRole('button', { name: 'More people options' }));
    fireEvent.click(screen.getByRole('menuitemcheckbox', { name: /small groups?/i }));
    expect(await screen.findByText('2 faces')).toBeTruthy();
    view.unmount();
  });

  it('uses disjoint cards, keeping the strongest match and no transitive batch decisions', () => {
    const pair = (keep: string, merge: string, similarity: number) => ({
      keep: { ...samplePeople[0], id: keep },
      merge: { ...samplePeople[0], id: merge },
      confidence: 1,
      similarity,
    });
    const suggestions = [
      pair('c', 'a', 0.54),
      pair('b', 'c', 0.65),
      pair('a', 'b', 0.92),
      pair('a', 'd', 0.8),
      pair('e', 'd', 0.6),
      pair('x', 'c', 0.51),
      pair('a', 'a', 0.99),
    ];
    const cards = groupSuggestions(suggestions);
    expect(cards.map((g) => [g.keep.id, g.candidates.map((c) => c.merge.id)])).toEqual([
      ['a', ['b', 'd']],
      ['x', ['c']],
    ]);
    // A deferred comparison is still available after a stronger match was rejected.
    expect(groupSuggestions(suggestions.filter((s) => s.keep.id === 'b'))[0].keep.id).toBe('b');
  });

  it.each([false, true])(
    'only batches matches on displayed cards (expanded %s)',
    async (expanded) => {
      const pairs = Array.from({ length: 14 }, (_, i) => ({
        keep: { ...samplePeople[0], id: `keep${i}`, name: `Person ${i}`, face_count: 50 - i },
        merge: { ...samplePeople[1], id: `match${i}`, cover_face_id: `example${i}`, face_count: 7 },
        similarity: 0.84,
        confidence: 0.96,
      }));
      const batches: Array<{
        groups: [string, string[]][];
        expected_versions: Record<string, number>;
      }> = [];
      let samples = 0;
      vi.stubGlobal(
        'fetch',
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = String(input);
          if (url.startsWith('/api/people/merge-suggestions'))
            return jsonResponse({ items: pairs });
          if (url.endsWith('/samples')) {
            samples++;
            return jsonResponse(['face-sample']);
          }
          if (url === '/api/people/merge-batch') {
            const body = JSON.parse(String(init?.body));
            batches.push(body);
            return jsonResponse({ merged: body.groups.length, people: [] });
          }
          return jsonResponse(null);
        }),
      );
      useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
      const { container } = render(<MergeSuggestionsPanel />);
      await screen.findByText(/Showing 12 of 14 profiles/);
      expect(screen.queryByText('Are these also Person 12?')).toBeNull();
      expect(container.querySelectorAll('.match-card')).toHaveLength(12);
      const card = container.querySelector<HTMLElement>('.match-card')!;
      const compare = within(card).getByText('Compare more photos');
      fireEvent.click(compare);
      const group = await within(card).findByText('Group 1 · Selected');
      expect(card.querySelector('.match-sample img[alt="Unnamed"]')).toBeTruthy();
      expect(samples).toBe(0);
      fireEvent.click(group);
      await within(card).findByAltText('Face sample');
      expect(samples).toBe(1);
      fireEvent.click(compare);
      await waitFor(() => expect(card.querySelector('.match-sample')).toBeNull());
      fireEvent.click(within(card).getByRole('button', { name: /^Group 1, 7 faces/ }));
      if (expanded) fireEvent.click(screen.getByRole('button', { name: 'Show more' }));
      const shown = expanded ? 14 : 12;
      fireEvent.click(screen.getByRole('button', { name: `Merge all ticked (${shown - 1})` }));
      expect(useFeedback.getState().confirm?.message).toContain(`${shown} displayed cards`);
      expect(batches).toHaveLength(0);
      await act(async () => {
        useFeedback.getState().answer(true);
      });
      await waitFor(() => expect(batches).toHaveLength(1));
      const selected = pairs.slice(1, shown);
      expect(batches[0].groups).toEqual(selected.map(({ keep, merge }) => [keep.id, [merge.id]]));
      expect(Object.keys(batches[0].expected_versions).sort()).toEqual(
        selected.flatMap(({ keep, merge }) => [keep.id, merge.id]).sort(),
      );
      expect(screen.getByText('Are these also Person 0?')).toBeTruthy();
      if (!expanded) expect(screen.getByText('Are these also Person 12?')).toBeTruthy();
    },
  );

  it.each([false, true])(
    'merges the ticked group and rejects the others only by choice (%s)',
    async (rejectOthers) => {
      const calls: Array<{ url: string; method: string; body?: unknown }> = [];
      const twin: PersonSummary = {
        ...samplePeople[0],
        id: 'p-twin',
        name: null,
        is_pinned: false,
        face_count: 7,
      };
      const unsure: PersonSummary = {
        ...samplePeople[0],
        id: 'p-unsure',
        name: null,
        face_count: 3,
      };
      vi.stubGlobal(
        'fetch',
        vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
          const url = String(input);
          const method = init?.method ?? 'GET';
          calls.push({ url, method, body: init?.body ? JSON.parse(String(init.body)) : undefined });
          if (url === '/api/people/merge-suggestions/dismiss') {
            return new Response(null, { status: 204 });
          }
          if (url === '/api/people/merge') {
            return jsonResponse({
              person: { ...samplePeople[0], face_count: 19 },
              merged_faces: 7,
            });
          }
          if (url.startsWith('/api/people/merge-suggestions')) {
            return jsonResponse({
              items: [
                { keep: samplePeople[0], merge: twin, similarity: 0.7, confidence: 0.9 },
                { keep: samplePeople[0], merge: unsure, similarity: 0.55, confidence: 0.1 },
              ],
            });
          }
          if (url.startsWith('/api/people')) {
            return jsonResponse({ items: [...samplePeople, twin, unsure] });
          }
          return jsonResponse({});
        }),
      );
      useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
      // The People page only links to the suggestions; they are answered under Clean up.
      const people = render(<PeopleView />);
      await screen.findByText(/1 match to check/);
      people.unmount();

      const view = render(<MergeSuggestionsPanel />);
      await screen.findByText(`Are these also ${samplePeople[0].name}?`);
      // The confident match starts ticked, the unsure one doesn't.
      expect(
        screen.getByRole('button', { name: /^Group 1, 7 faces/ }).getAttribute('aria-pressed'),
      ).toBe('true');
      expect(
        screen.getByRole('button', { name: /^Group 2, 3 faces/ }).getAttribute('aria-pressed'),
      ).toBe('false');
      const reject = screen.getByRole('checkbox', { name: /Also mark the 1 unticked group/ });
      expect((reject as HTMLInputElement).checked).toBe(false);
      if (rejectOthers) fireEvent.click(reject);
      fireEvent.click(screen.getByRole('button', { name: 'Merge 1' }));
      if (rejectOthers) await screen.findByText('Nothing to check');
      else {
        await screen.findByRole('button', { name: 'None are the same' });
        expect(screen.getByRole('button', { name: /^Group 1, 3 faces/ })).toBeTruthy();
        expect(screen.queryByRole('button', { name: /Merge all ticked/ })).toBeNull();
      }
      expect(calls.find((c) => c.url === '/api/people/merge')?.body).toEqual({
        source_person_ids: ['p-twin'],
        target_person_id: samplePeople[0].id,
        respect_not_same: true,
        dismiss_ids: rejectOthers ? ['p-unsure'] : [],
        expected_versions: {
          [samplePeople[0].id]: samplePeople[0].updated_at_ms,
          'p-twin': twin.updated_at_ms,
          ...(rejectOthers ? { 'p-unsure': unsure.updated_at_ms } : {}),
        },
      });
      view.unmount();
    },
  );

  it('renders Admin controls, opens Person Detail timeline, and runs rename/merge/cluster for admin', async () => {
    const calls: Array<{ url: string; method: string; body?: unknown }> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ url, method, body });

        if (
          url.startsWith('/api/people?include_hidden=true') ||
          url === '/api/people' ||
          url.startsWith('/api/people?')
        ) {
          const renamed = calls.some(
            (c) => c.url === '/api/people/p-alice' && c.method === 'PATCH',
          );
          return jsonResponse({
            items: renamed ? [{ ...samplePeople[0], name: 'Alice T.' }] : samplePeople,
          });
        }
        if (url === '/api/people/p-alice' && method === 'GET') {
          return jsonResponse(samplePeople[0]);
        }
        if (url.startsWith('/api/people/p-alice/assets')) {
          return jsonResponse({ items: [ocrPhotoAsset], next_cursor: null, total_count: 1 });
        }
        if (url === '/api/people/p-alice' && method === 'PATCH') {
          return jsonResponse({ ...samplePeople[0], name: 'Alice T.' });
        }
        if (url === '/api/people/merge') {
          return jsonResponse({ person: { ...samplePeople[0], face_count: 17 }, merged_faces: 3 });
        }
        if (url === '/api/people/cluster') {
          return jsonResponse({ clusters_created: 1, faces_assigned: 4 }, 202);
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
    render(
      <>
        <FeedbackHost />
        <PeopleView />
      </>,
    );

    await screen.findByText('Alice');
    expect(screen.getAllByRole('button', { name: /Rename/i }).length).toBeGreaterThan(0);
    // A menu opened with the keyboard keeps arrows and Escape local.
    const more = screen.getByRole('button', { name: 'More people options' });
    fireEvent.keyDown(more, { key: 'ArrowDown' });
    const first = screen.getByRole('menuitem', { name: /Merge people/i });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: 'ArrowDown' });
    expect(document.activeElement).toBe(
      screen.getByRole('menuitem', { name: /Run face clustering/i }),
    );
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByRole('menu')).toBeNull();
    expect(document.activeElement).toBe(more);
    fireEvent.click(more);
    expect(screen.getByRole('menuitem', { name: /Merge people/i })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: /Run face clustering/i })).toBeTruthy();
    expect(screen.getByRole('menuitemcheckbox', { name: /Show hidden people/i })).toBeTruthy();

    // Run Face Clustering
    await act(async () => {
      fireEvent.click(screen.getByRole('menuitem', { name: /Run face clustering/i }));
    });
    expect(calls.some((c) => c.url === '/api/people/cluster' && c.method === 'POST')).toBe(true);

    // Merge People multi-select
    fireEvent.click(screen.getByRole('button', { name: 'More people options' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Merge people/i }));
    fireEvent.click(await screen.findByRole('button', { name: 'Alice' }));
    fireEvent.click(screen.getByRole('button', { name: 'Unnamed' }));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Merge Selected/i }));
    });
    expect(calls.some((c) => c.url === '/api/people/merge' && c.method === 'POST')).toBe(true);

    // Open Person Detail and inline rename
    await act(async () => {
      fireEvent.click(await screen.findByRole('button', { name: 'Alice' }));
    });
    await screen.findByRole('button', { name: /Back to People/i });
    const nameInput = screen.getByLabelText('Person name');
    fireEvent.change(nameInput, { target: { value: 'Alice T.' } });
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    });
    expect(calls.some((c) => c.url === '/api/people/p-alice' && c.method === 'PATCH')).toBe(true);
    expect(screen.getByText('Alice T.')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /Back to People/i }));
    await screen.findByRole('button', { name: 'More people options' });
  });
});

describe('AiModelsPanel & SettingsView RBAC', () => {
  it('renders hardware recommendation, ONNX EP status, all model cards, tier switcher, and pause/resume toggle', async () => {
    let paused = false;
    const calls: Array<{ url: string; method: string; body?: unknown }> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        const body = init?.body ? JSON.parse(String(init.body)) : undefined;
        calls.push({ url, method, body });

        if (url === '/api/admin/ai/models' && method === 'GET') {
          return jsonResponse({
            ...sampleAiDashboard,
            state: { ...sampleAiDashboard.state, paused },
          });
        }
        if (url === '/api/admin/ai/tier' && method === 'POST') {
          return new Response(null, { status: 202 });
        }
        if (url === '/api/admin/ai/pause' && method === 'POST') {
          paused = true;
          const nextState: AiIndexStateView = { ...sampleAiDashboard.state, paused: true };
          return jsonResponse(nextState);
        }
        if (url === '/api/admin/ai/resume' && method === 'POST') {
          paused = false;
          const nextState: AiIndexStateView = { ...sampleAiDashboard.state, paused: false };
          return jsonResponse(nextState);
        }
        if (url === '/api/admin/ai/models/siglip2-base/download' && method === 'POST') {
          return new Response(null, { status: 202 });
        }
        if (url === '/api/admin/ai/models/auraface-v1/cancel' && method === 'POST') {
          return new Response(null, { status: 200 });
        }
        if (url === '/api/admin/ai/models/siglip2-large' && method === 'DELETE') {
          return new Response(null, { status: 204 });
        }
        if (url === '/api/admin/ai/settings' && method === 'PATCH') {
          return jsonResponse({ ...sampleAiDashboard.state, idle_unload_secs: 900 });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    useAppStore.setState({ initialized: true, authenticated: true, user: sampleAdmin });
    const { container } = render(
      <>
        <FeedbackHost />
        <AiModelsPanel />
      </>,
    );

    await screen.findByText(/36\.0 GB of memory/i);
    expect(screen.getByText(/Suggested: Smart Search/i)).toBeTruthy();
    expect(screen.getByTestId('ai-ep-badge').textContent).toBe('CoreML ANE');

    // Verify model cards render
    for (const modelId of [
      'siglip2-base',
      'siglip2-large',
      'siglip2-so400m',
      'yunet',
      'auraface-v1',
      'pp-ocrv6-det',
      'pp-ocrv6-rec',
    ]) {
      expect(container.querySelector(`[data-model-id="${modelId}"]`)).not.toBeNull();
    }

    // Tier switcher
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /2\.3 GB download/ }));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/ai/tier' &&
          c.method === 'POST' &&
          (c.body as { tier?: string })?.tier === 'tier3',
      ),
    ).toBe(true);

    // Text in Photos quality switcher (Standard is selected by default)
    expect(
      screen.getByRole('button', { name: /31 MB download/ }).getAttribute('aria-pressed'),
    ).toBe('true');
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /139 MB download/ }));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/ai/settings' &&
          c.method === 'PATCH' &&
          (c.body as { ocr_quality?: string })?.ocr_quality === 'better',
      ),
    ).toBe(true);

    // Pause -> Resume toggle
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Pause Indexing/i }));
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/pause' && c.method === 'POST')).toBe(true);

    const resumeBtn = await screen.findByRole('button', { name: /Resume Indexing/i });
    await act(async () => {
      fireEvent.click(resumeBtn);
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/resume' && c.method === 'POST')).toBe(true);

    // Model actions: Download, Cancel, Delete
    const baseCard = container.querySelector('[data-model-id="siglip2-base"]') as HTMLElement;
    await act(async () => {
      fireEvent.click(within(baseCard).getByRole('button', { name: 'Download' }));
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/models/siglip2-base/download')).toBe(true);

    const auraCard = container.querySelector('[data-model-id="auraface-v1"]') as HTMLElement;
    await act(async () => {
      fireEvent.click(within(auraCard).getByRole('button', { name: 'Cancel' }));
    });
    expect(calls.some((c) => c.url === '/api/admin/ai/models/auraface-v1/cancel')).toBe(true);

    const largeCard = container.querySelector('[data-model-id="siglip2-large"]') as HTMLElement;
    await act(async () => {
      fireEvent.click(within(largeCard).getByRole('button', { name: 'Delete' }));
    });
    const confirmBtn = await screen.findByRole('button', { name: 'Remove Model' });
    await act(async () => {
      fireEvent.click(confirmBtn);
    });
    expect(
      calls.some((c) => c.url === '/api/admin/ai/models/siglip2-large' && c.method === 'DELETE'),
    ).toBe(true);

    // Idle unload timeout selector
    await act(async () => {
      fireEvent.click(screen.getByRole('combobox', { name: 'Free analysis memory when idle' }));
    });
    await act(async () => {
      fireEvent.click(screen.getByRole('option', { name: 'After 15 minutes' }));
    });
    expect(
      calls.some(
        (c) =>
          c.url === '/api/admin/ai/settings' &&
          c.method === 'PATCH' &&
          (c.body as { idle_unload_secs?: number })?.idle_unload_secs === 900,
      ),
    ).toBe(true);
  });

  it('hides AiModelsPanel in SettingsView for viewer and contributor', () => {
    for (const nonAdmin of [sampleViewer, sampleContributor]) {
      useAppStore.setState({
        initialized: true,
        authenticated: true,
        user: nonAdmin,
        allowedFolderIds: ['f-1'],
        folders: [sampleFolder],
        systemInfo: sampleSystemInfo,
      });

      const view = render(<SettingsView />);
      expect(screen.queryByText('Local AI & Models')).toBeNull();
      expect(screen.queryByTestId('ai-ep-badge')).toBeNull();
      view.unmount();
    }
  });
});

describe('SearchResultsView viewer', () => {
  it.each([503, 409])(
    'retries the failed page or refreshes an expired ranking (%i)',
    async (status) => {
      const cursor = { kind: 'ranked' as const, token: 'token', position: 1 };
      const requests: Array<{ cursor?: unknown; offset?: number; query?: string }> = [];
      vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
        if (url !== '/api/search') return jsonResponse({ items: [] });
        requests.push(JSON.parse(String(init.body)));
        if (requests.length === 1) return jsonResponse({ error: { message: 'Try again' } }, status);
        return jsonResponse({
          ...sampleSearchResponse,
          items: status === 409 ? sampleSearchResponse.items : sampleSearchResponse.items.slice(1),
          next_cursor: null,
        });
      });
      useAppStore.setState({
        initialized: true,
        authenticated: true,
        user: sampleAdmin,
        searchActive: true,
        searchQuery: 'draft text',
        searchRequest: { mode: 'hybrid', query: 'sunset', limit: 60, offset: 0 },
        searchResponse: {
          ...sampleSearchResponse,
          items: sampleSearchResponse.items.slice(0, 1),
          next_cursor: cursor,
        },
      });
      render(<SearchResultsView />);
      expect(screen.getByText('Results for "sunset"')).toBeTruthy();
      fireEvent.click(screen.getByRole('button', { name: /Load More/ }));
      const retry = await screen.findByRole('button', {
        name: status === 409 ? 'Refresh results' : 'Retry',
      });
      expect(screen.getByRole('button', { name: /Open Beach Sunset Clip/i })).toBeTruthy();
      if (status === 409) expect(screen.queryByRole('button', { name: /Load More/ })).toBeNull();
      fireEvent.click(retry);
      await screen.findByText('OCR: RECEIPT');
      expect(requests.map((r) => r.cursor)).toEqual([cursor, status === 409 ? undefined : cursor]);
      expect(requests[1].offset).toBe(status === 409 ? 0 : 1);
      expect(requests[1].query).toBe('sunset');
      expect(useAppStore.getState().searchQuery).toBe('draft text');
      expect(useAppStore.getState().searchResponse?.items).toHaveLength(2);
    },
  );

  it('loads the next page of results when the viewer nears the end', async () => {
    const searchCalls: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url === '/api/people') return jsonResponse({ items: samplePeople });
        if (url === '/api/search') {
          searchCalls.push(JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>);
          return jsonResponse({
            ...sampleSearchResponse,
            items: sampleSearchResponse.items.slice(1),
          });
        }
        throw new Error(`Unexpected fetch: ${url}`);
      }),
    );
    useAppStore.setState({
      initialized: true,
      authenticated: true,
      user: sampleAdmin,
      searchActive: true,
      searchQuery: 'sunset',
      searchResponse: { ...sampleSearchResponse, items: sampleSearchResponse.items.slice(0, 1) },
    });
    render(<SearchResultsView />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /Open Beach Sunset Clip/i }));
    });
    await waitFor(() =>
      expect(useAppStore.getState().lightboxAssetIds).toEqual(['asset-vid-24', 'asset-ocr-1']),
    );
    expect(searchCalls[0]?.offset).toBe(1);
  });
});

describe('VideoPlayer', () => {
  const hideWith = (coarse: boolean) => {
    const original = window.matchMedia;
    window.matchMedia = ((query: string) => ({ matches: coarse, media: query })) as never;
    const { container } = render(
      <VideoPlayer
        playback={{
          mode: 'direct',
          direct_url: '/api/media/v/original',
          hls_url: null,
          live_video_url: null,
          has_raw: false,
          preview_url: '/p',
          thumb_url: '/t',
          original_url: '/api/media/v/original',
        }}
      />,
    );
    const video = container.querySelector('video')!;
    const pause = vi.fn();
    Object.defineProperty(video, 'paused', { configurable: true, get: () => false });
    Object.defineProperty(video, 'pause', { configurable: true, value: pause });
    const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
    try {
      document.dispatchEvent(new Event('visibilitychange'));
    } finally {
      hidden.mockRestore();
      window.matchMedia = original;
    }
    return pause;
  };

  it('pauses on a phone when the tab is hidden', () => {
    expect(hideWith(true)).toHaveBeenCalledTimes(1);
  });

  it('keeps playing in a desktop browser when the tab is hidden', () => {
    expect(hideWith(false)).not.toHaveBeenCalled();
  });
});
