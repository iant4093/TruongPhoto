// @vitest-environment jsdom
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Lightbox } from '../src/components/Lightbox';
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

async function openAndZoom(detail: AssetDetail) {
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
  fireEvent.click(img);
  return container;
}

describe('Lightbox zoom', () => {
  beforeEach(() => {
    useAppStore.getState().resetForTest();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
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
