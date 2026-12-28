/**
 * Photo viewer helpers kept outside the component: version labels, screen-size checks, and the
 * in-memory caches of asset details and decoded previews that make switching photos instant.
 */
import { observeVisibility, pageHidden } from '../../lib/pageVisibility';
import { onProfileReset } from '../../lib/profileCache';
import type React from 'react';
import { mediaPreviewUrl, mediaThumbUrl } from '../../lib/api';
import { isTauri } from '../../lib/tauri';
import type { AssetDetail, StackMemberView } from '../../types/api';

export function formatStackVersionLabel(
  member: StackMemberView,
  members: StackMemberView[],
): string {
  const base =
    member.stack_role === 'edited'
      ? 'Edited'
      : member.stack_role === 'raw' || member.is_raw
        ? 'RAW'
        : member.stack_role === 'jpeg'
          ? 'JPEG'
          : member.extension.toUpperCase() || 'Version';
  const sameRole = members.filter((m) => {
    const mb =
      m.stack_role === 'edited'
        ? 'Edited'
        : m.stack_role === 'raw' || m.is_raw
          ? 'RAW'
          : m.stack_role === 'jpeg'
            ? 'JPEG'
            : m.extension.toUpperCase() || 'Version';
    return mb === base;
  });
  if (sameRole.length <= 1) return base;
  const idx = sameRole.findIndex((m) => m.asset_id === member.asset_id);
  return `${base} ${idx + 1}`;
}

export function readIsMobileViewport(): boolean {
  if (typeof window === 'undefined') return false;
  if (typeof window.matchMedia === 'function') {
    return window.matchMedia('(max-width: 767px)').matches;
  }
  return window.innerWidth <= 767;
}

/** Phones get 1280 px previews (`?size=1280`): as sharp on a phone screen, about half the bytes. */
export function sizedPreviewUrl(url: string): string {
  if (!readIsMobileViewport() || !url.includes('/preview')) return url;
  return `${url}${url.includes('?') ? '&' : '?'}size=1280`;
}

/** Preview URL of an asset for this screen size. */
export function previewUrlFor(serverUrl: string | null | undefined, assetId: string): string {
  return sizedPreviewUrl(serverUrl ?? mediaPreviewUrl(assetId));
}

let viewerThumbHint: { id: string; url: string } | null = null;

/**
 * Remembers the thumbnail URL the grid shows for the photo being opened. That copy is already in
 * the browser's cache, so the viewer's first frame can show it at once.
 */
export function setViewerThumbHint(id: string, url: string): void {
  viewerThumbHint = { id, url };
}

/** Thumbnail URL the viewer shows under a photo's preview until the preview is ready. */
export function viewerThumbUrl(id: string): string {
  return viewerThumbHint?.id === id ? viewerThumbHint.url : mediaThumbUrl(id);
}

export function canUseNativeWebShare(): boolean {
  if (isTauri() || typeof navigator === 'undefined') return false;
  return typeof navigator.share === 'function' && typeof navigator.canShare === 'function';
}

const MAX_DETAIL_CACHE = 80;
const MAX_PRELOAD_IMAGES = 5;
export const SLIDE_TRANSITION_MS = 240;

export const detailCache = new Map<string, AssetDetail>();
const previewImageCache = new Map<string, HTMLImageElement>();
class DecodedUrls extends Set<string> {
  add(url: string): this {
    this.delete(url);
    if (this.size >= 64) {
      const oldest = this.values().next().value;
      if (oldest !== undefined) this.delete(oldest);
    }
    return super.add(url);
  }
}
export const decodedUrlSet = new DecodedUrls();

export function getCachedDetail(id: string): AssetDetail | null {
  const hit = detailCache.get(id) ?? null;
  if (hit) {
    detailCache.delete(id);
    detailCache.set(id, hit);
  }
  return hit;
}

export function setCachedDetail(id: string, detail: AssetDetail): void {
  if (detailCache.has(id)) detailCache.delete(id);
  detailCache.set(id, detail);
  if (detailCache.size > MAX_DETAIL_CACHE) {
    const oldest = detailCache.keys().next().value;
    if (oldest !== undefined) detailCache.delete(oldest);
  }
}

export function preloadPreviewUrl(url: string): void {
  if (typeof Image === 'undefined' || pageHidden()) return;
  if (previewImageCache.has(url)) {
    const existing = previewImageCache.get(url)!;
    previewImageCache.delete(url);
    previewImageCache.set(url, existing);
    return;
  }
  const img = new Image();
  img.decoding = 'async';
  const decoded = () => {
    if (previewImageCache.get(url) === img) decodedUrlSet.add(url);
  };
  img.onload = decoded;
  img.onerror = () => {
    if (previewImageCache.get(url) === img) releasePreview(url);
  };
  previewImageCache.set(url, img);
  img.src = url;
  if (typeof img.decode === 'function')
    void img
      .decode()
      .then(decoded)
      .catch(() => {});
  if (previewImageCache.size > MAX_PRELOAD_IMAGES) {
    const oldest = previewImageCache.keys().next().value;
    if (oldest !== undefined) releasePreview(oldest);
  }
}

export function releasePreview(url: string) {
  const img = previewImageCache.get(url);
  previewImageCache.delete(url);
  decodedUrlSet.delete(url);
  if (img) {
    img.onload = null;
    img.onerror = null;
    if (!img.complete) img.removeAttribute('src');
  }
}

/** Dropping the viewer also drops its large decoded images, even if the
 * application remains visible and the user continues into another view. */
export function releasePreviewImages(): void {
  for (const url of previewImageCache.keys()) releasePreview(url);
  decodedUrlSet.clear();
}

export function clearLightboxCaches(): void {
  detailCache.clear();
  releasePreviewImages();
  viewerThumbHint = null;
}
onProfileReset(clearLightboxCaches);
if (typeof document !== 'undefined')
  observeVisibility(() => {
    if (pageHidden()) clearLightboxCaches();
  });

export function touchDistance(a: React.Touch, b: React.Touch): number {
  const dx = a.clientX - b.clientX;
  const dy = a.clientY - b.clientY;
  return Math.hypot(dx, dy);
}
