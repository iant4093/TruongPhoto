// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Lightbox } from '../src/components/Lightbox';
import { setViewerThumbHint } from '../src/components/lightbox/lightboxCache';
import { setDesktopHidden } from '../src/lib/pageVisibility';
import { useAppStore } from '../src/store/useAppStore';
import type { AssetDetail } from '../src/types/api';

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  });
}

function photoDetail(id: string, fileName: string, ext: string): AssetDetail {
  return {
    summary: {
      id,
      folder_id: 'f-1',
      kind: 'photo',
      capture_at_ms: 1_700_000_000_000,
      width: 5712,
      height: 4284,
      duration_ms: null,
      aspect_ratio: 4 / 3,
      is_favorite: false,
      deleted_at_ms: null,
      thumb_rel_path: 'aa/bb.webp',
      thumb_ready: true,
      title: 'Zoom Photo',
      rating: null,
      gps_lat: null,
      gps_lon: null,
      geo_city: null,
      geo_country: null,
      camera_model: 'iPhone',
    },
    files: [
      {
        id: `${id}-file`,
        asset_id: id,
        folder_id: 'f-1',
        rel_path: `2026/${fileName}`,
        file_role: 'primary',
        mime_type: `image/${ext}`,
        extension: ext,
        file_size: 3_000_000,
        mtime_ms: 1_763_500_000_000,
        partial_blake3: 'abc',
        content_identifier: null,
        embedded_video_offset: null,
        embedded_video_length: null,
        is_missing: false,
      },
    ],
    photo_meta: null,
    video_meta: null,
    overrides: null,
    tags: [],
    histogram: null,
    album_ids: [],
    playback: {
      mode: 'image',
      direct_url: null,
      hls_url: null,
      live_video_url: null,
      has_raw: false,
      preview_url: `/api/media/${id}/preview`,
      thumb_url: `/api/media/${id}/thumb`,
      original_url: `/api/media/${id}/original`,
    },
  };
}

async function openViewer(detail: AssetDetail) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      if (String(input) === `/api/assets/${detail.summary.id}`) return jsonResponse(detail);
      throw new Error(`Unexpected fetch: ${String(input)}`);
    }),
  );
  useAppStore.setState({
    authenticated: true,
    lightboxAssetId: detail.summary.id,
    lightboxAssetIds: [detail.summary.id],
  });
  const { container } = render(<Lightbox />);
  const img = await screen.findByAltText('Zoom Photo');
  return { container, img: img as HTMLImageElement };
}

async function openAndZoom(detail: AssetDetail) {
  const { container, img } = await openViewer(detail);
  fireEvent.click(img);
  return container;
}

/** Lays the preview out as a 1000x500 box holding a 400x500 photo (bars on both sides). */
function layOutPortraitPreview(img: HTMLImageElement) {
  const define = (name: string, value: number) =>
    Object.defineProperty(img, name, { configurable: true, get: () => value });
  define('offsetWidth', 1000);
  define('offsetHeight', 500);
  define('naturalWidth', 400);
  define('naturalHeight', 500);
  img.getBoundingClientRect = () =>
    ({
      left: 0,
      top: 0,
      right: 1000,
      bottom: 500,
      width: 1000,
      height: 500,
      x: 0,
      y: 0,
    }) as DOMRect;
}

describe('Lightbox open', () => {
  beforeEach(() => {
    useAppStore.getState().resetForTest();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('lets a stalled details read time out, aborts it and retries only on request', async () => {
    vi.useFakeTimers();
    try {
      const data = photoDetail('delayed', 'slow.jpg', 'jpeg');
      const read = vi
        .fn()
        .mockImplementationOnce(() => new Promise<Response>(() => {}))
        .mockResolvedValueOnce(jsonResponse(data));
      vi.stubGlobal('fetch', read);
      useAppStore.setState({
        authenticated: true,
        lightboxAssetId: 'delayed',
        lightboxAssetIds: ['delayed'],
      });
      render(<Lightbox />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(30_001);
      });
      expect(read.mock.calls[0][1].signal.aborted).toBe(true);
      expect(read).toHaveBeenCalledTimes(1);
      await act(async () => {
        fireEvent.click(screen.getByText('Retry details'));
      });
      expect(read).toHaveBeenCalledTimes(2);
      expect(screen.getByAltText('Zoom Photo')).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it('retries failed previews and ignores a previous decode that finishes after retry', async () => {
    const data = photoDetail('retry', 'retry.jpg', 'jpeg');
    data.playback.preview_url += '?v=8';
    const { img, container } = await openViewer(data);
    layOutPortraitPreview(img);
    let finish!: () => void;
    Object.defineProperty(img, 'decode', {
      value: () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    });
    fireEvent.load(img);
    fireEvent.error(img);
    fireEvent.click(screen.getByRole('button', { name: 'Retry preview' }));
    const next = screen.getByAltText('Zoom Photo') as HTMLImageElement;
    expect(next).not.toBe(img);
    expect(next.getAttribute('src')).toBe('/api/media/retry/preview?v=8&retry=1');
    await act(async () => finish());
    expect(next.style.opacity).toBe('0');
    expect(container.querySelector('.lightbox-media-underlay')).toBeTruthy();
    layOutPortraitPreview(next);
    fireEvent.load(next);
    expect(next.style.opacity).toBe('1');
    expect(screen.queryByText('Retry preview')).toBeNull();
  });

  it('paces repeated attempts and keeps the size query on a retry', async () => {
    const data = photoDetail('phone', 'phone.jpg', 'jpeg');
    data.playback.preview_url += '?size=1280';
    const { img } = await openViewer(data);
    fireEvent.error(img);
    fireEvent.click(screen.getByRole('button', { name: 'Retry preview' }));
    vi.useFakeTimers();
    try {
      const retry = screen.getByAltText('Zoom Photo');
      expect(retry.getAttribute('src')).toBe('/api/media/phone/preview?size=1280&retry=1');
      fireEvent.error(retry);
      const button = screen.getByRole('button', { name: 'Retry preview' }) as HTMLButtonElement;
      expect(button.disabled).toBe(true);
      act(() => vi.advanceTimersByTime(3000));
      expect(button.disabled).toBe(false);
      fireEvent.click(button);
      expect(screen.getByAltText('Zoom Photo').getAttribute('src')).toBe(
        '/api/media/phone/preview?size=1280&retry=2',
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it('starts from the thumbnail the grid already shows', async () => {
    setViewerThumbHint('asset-open', '/api/media/asset-open/thumb?v=7');
    const { container } = await openViewer(photoDetail('asset-open', 'IMG_0003.JPG', 'jpeg'));
    const underlay = container.querySelector('.lightbox-media-underlay');
    expect(underlay?.getAttribute('src')).toBe('/api/media/asset-open/thumb?v=7');
  });

  it('zooms only when the click lands on the photo, not the bars beside it', async () => {
    const { container, img } = await openViewer(photoDetail('asset-bars', 'IMG_0004.JPG', 'jpeg'));
    layOutPortraitPreview(img);
    const surface = container.querySelector<HTMLElement>('.lightbox-zoom-surface')!;

    fireEvent.click(img, { clientX: 60, clientY: 250 });
    expect(surface.style.transform).toContain('scale(1)');

    fireEvent.click(img, { clientX: 520, clientY: 250 });
    expect(surface.style.transform).toContain('scale(2.25)');
  });
});

describe('Lightbox zoom', () => {
  beforeEach(() => {
    useAppStore.getState().resetForTest();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('refreshes edited pixels without losing zoom, ignores unrelated saves and waits in the tray', async () => {
    const data = photoDetail('watched', 'full.jpg', 'jpeg');
    const { img, container } = await openViewer(data);
    layOutPortraitPreview(img);
    fireEvent.load(img);
    fireEvent.click(img, { clientX: 500, clientY: 250 });
    const first = await screen.findByTestId('lightbox-hires-layer');
    fireEvent.load(first);
    const changed = () => useAppStore.setState((s) => ({ mediaRefresh: s.mediaRefresh + 1 }));
    const edit = (rev: number) => {
      data.playback.preview_url = `/api/media/watched/preview?rev=${rev}`;
      data.playback.original_url = `/api/media/watched/original?rev=${rev}`;
    };
    await act(async () => changed());
    expect(screen.getByTestId('lightbox-hires-layer')).toBe(first);
    edit(1);
    await act(async () => changed());
    await waitFor(() => expect(img.getAttribute('src')).toBe(data.playback.preview_url));
    const layer = screen.getByTestId('lightbox-hires-layer');
    expect(layer).not.toBe(first);
    expect(layer.getAttribute('src')).toBe(data.playback.original_url);
    expect(container.querySelector('.lightbox-zoom-btn')?.getAttribute('aria-pressed')).toBe(
      'true',
    );
    expect(container.querySelector('a[download]')?.getAttribute('href')).toBe(
      data.playback.original_url + '&download=1',
    );
    const count = vi.mocked(fetch).mock.calls.length;
    try {
      act(() => setDesktopHidden(true));
      edit(2);
      act(() => {
        changed();
        changed();
        changed();
      });
      expect(vi.mocked(fetch).mock.calls.length).toBe(count);
    } finally {
      await act(async () => setDesktopHidden(false));
    }
    await waitFor(() => expect(img.getAttribute('src')).toBe(data.playback.preview_url));
    expect(vi.mocked(fetch).mock.calls.length).toBe(count + 1);
  });

  it('allows full resolution retry, briefly holds the original on zoom out and releases it when hidden', async () => {
    const { img } = await openViewer(photoDetail('drop-original', 'full.jpg', 'jpeg'));
    layOutPortraitPreview(img);
    fireEvent.load(img);
    const zoom = () => fireEvent.click(img, { clientX: 500, clientY: 250 });
    zoom();
    const first = await screen.findByTestId('lightbox-hires-layer');
    fireEvent.error(first);
    fireEvent.click(screen.getByText('Retry full resolution'));
    const full = screen.getByTestId('lightbox-hires-layer');
    expect(full).not.toBe(first);
    expect(full.getAttribute('src')).toBe('/api/media/drop-original/original?retry=1');
    fireEvent.load(full);
    vi.useFakeTimers();
    try {
      zoom();
      act(() => vi.advanceTimersByTime(1000));
      expect(screen.queryByTestId('lightbox-hires-layer')).toBeTruthy();
      act(() => vi.advanceTimersByTime(8000));
      expect(screen.queryByTestId('lightbox-hires-layer')).toBeNull();
      zoom();
      expect(screen.getByTestId('lightbox-hires-layer').getAttribute('src')).toBe(
        '/api/media/drop-original/original',
      );
      vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
      fireEvent(document, new Event('visibilitychange'));
      expect(screen.queryByTestId('lightbox-hires-layer')).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('uses the visible RAW for hit testing and restores the preview at fit', async () => {
    const detail = photoDetail('single-cr3', 'frame.cr3', 'cr3');
    detail.playback.has_raw = true;
    const { container, img } = await openViewer(detail);
    const surface = container.querySelector<HTMLElement>('.lightbox-zoom-surface')!;
    layOutPortraitPreview(img);
    fireEvent.load(img);
    fireEvent.click(screen.getByRole('button', { name: 'RAW' }));
    const layer = (await screen.findByTestId('lightbox-hires-layer')) as HTMLImageElement;
    expect(img.style.opacity).toBe('1');
    expect(screen.getByText(/Loading RAW…/)).toBeTruthy();
    layOutPortraitPreview(layer);
    Object.defineProperty(layer, 'naturalWidth', { value: 1000 });
    fireEvent.load(layer);
    await screen.findByText(/RAW · 1000 × 500 px/);
    expect(img.style.opacity).toBe('0');
    expect(layer.style.opacity).toBe('1');
    fireEvent.click(img, { clientX: 120, clientY: 250 });
    expect(surface.style.transform).toContain('scale(2.25)');
    fireEvent.click(screen.getByRole('button', { name: 'Fit photo to window' }));
    fireEvent.click(screen.getByRole('button', { name: 'Preview' }));
    expect(img.style.opacity).toBe('1');
    expect(layer.style.opacity).toBe('0');
    expect(screen.queryByText(/RAW ·/)).toBeNull();
    fireEvent.click(img, { clientX: 120, clientY: 250 });
    expect(surface.style.transform).toContain('scale(1)');
  });

  it.each([
    ['jpg', ''],
    ['heic', '&mode=raw_demosaic'],
  ])('keeps the %s companion on zoom until RAW is selected', async (ext, mode) => {
    const id = 'paired-' + ext;
    const detail = photoDetail(id, 'frame.cr3', 'cr3');
    detail.summary.kind = 'raw_jpg_stack';
    detail.playback.has_raw = true;
    detail.playback.original_url += '?rev=7';
    detail.files[0].file_role = 'raw';
    detail.files.push({
      ...detail.files[0],
      id: 'companion',
      file_role: 'jpeg_companion',
      rel_path: '2026/frame.' + ext,
      extension: ext,
      mime_type: ext === 'jpg' ? 'image/jpeg' : 'image/heic',
    });
    await openAndZoom(detail);
    const current = () => screen.getByTestId('lightbox-hires-layer').getAttribute('src');
    const preview = detail.playback.original_url + '&file_role=jpeg_companion' + mode;
    await waitFor(() => expect(current()).toBe(preview));
    fireEvent.click(screen.getByRole('button', { name: 'RAW' }));
    await waitFor(() =>
      expect(current()).toBe(detail.playback.original_url + '&mode=raw_demosaic'),
    );
    const layer = screen.getByTestId('lightbox-hires-layer');
    Object.defineProperty(layer, 'naturalWidth', { value: 640 });
    Object.defineProperty(layer, 'naturalHeight', { value: 480 });
    fireEvent.load(layer);
    await screen.findByText(/RAW · 640 × 480 px/);
    fireEvent.click(screen.getByRole('button', { name: 'Preview' }));
    expect(screen.queryByText(/RAW ·/)).toBeNull();
    await waitFor(() => expect(current()).toBe(preview));
    fireEvent.click(screen.getByRole('button', { name: 'Toggle info' }));
    const link = await screen.findByRole('link', { name: 'Download 2026/frame.' + ext });
    expect(link.getAttribute('href')).toBe(
      detail.playback.original_url + '&file_role=jpeg_companion&download=1',
    );
    expect(screen.getByRole('link', { name: 'Download 2026/frame.cr3' }).getAttribute('href')).toBe(
      detail.playback.original_url + '&file_role=raw&download=1',
    );
  });

  it('zooms an iPhone HEIC into the full-resolution conversion', async () => {
    await openAndZoom(photoDetail('asset-heic', 'IMG_0001.HEIC', 'heic'));
    const hires = await screen.findByTestId('lightbox-hires-layer');
    expect(hires.getAttribute('src')).toBe('/api/media/asset-heic/original?mode=raw_demosaic');
  });

  it('zooms a JPEG into the original and lets the surface redraw sharp once still', async () => {
    const container = await openAndZoom(photoDetail('asset-jpg', 'IMG_0002.JPG', 'jpeg'));
    const hires = await screen.findByTestId('lightbox-hires-layer');
    expect(hires.getAttribute('src')).toBe('/api/media/asset-jpg/original');

    const surface = container.querySelector<HTMLElement>('.lightbox-zoom-surface');
    expect(surface).toBeTruthy();
    // A click zoom keeps its transition settings, but the GPU-layer hint must still drop.
    await waitFor(() => expect(surface!.style.willChange).toBe('auto'), { timeout: 1500 });
    expect(surface!.style.transform).toContain('scale(2.25)');
    expect(surface!.style.transform).not.toContain('translate3d');
  });
});
