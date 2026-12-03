/**
 * ThumbHash decoder (format by Evan Wallace, MIT) for the blurred placeholders shown while
 * timeline thumbnails load. The server encodes opaque photos only (`crates/truongphoto-media/src/thumbhash.rs`).
 */

/** Longest edge of the decoded placeholder; it is stretched with smoothing, so tiny is fine. */
const DECODE_EDGE = 24;
/** Decoded data URLs kept in memory (a few screens of tiles). */
const CACHE_LIMIT = 3000;

const cache = new Map<string, string>();

function base64ToBytes(value: string): Uint8Array | null {
  try {
    const padded = value + '='.repeat((4 - (value.length % 4)) % 4);
    const binary = atob(padded);
    const out = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) out[i] = binary.charCodeAt(i);
    return out;
  } catch {
    return null;
  }
}

/** Decodes a ThumbHash into RGBA pixels at most `maxEdge` pixels on its longest side. */
export function thumbHashToRgba(
  hash: Uint8Array,
  maxEdge = DECODE_EDGE,
): { w: number; h: number; rgba: Uint8ClampedArray<ArrayBuffer> } | null {
  if (hash.length < 5) return null;
  const header24 = hash[0] | (hash[1] << 8) | (hash[2] << 16);
  const header16 = hash[3] | (hash[4] << 8);
  const lDc = (header24 & 63) / 63;
  const pDc = ((header24 >> 6) & 63) / 31.5 - 1;
  const qDc = ((header24 >> 12) & 63) / 31.5 - 1;
  const lScale = ((header24 >> 18) & 31) / 31;
  const hasAlpha = (header24 >> 23) & 1;
  if (hasAlpha) return null; // never produced for photos
  const pScale = ((header16 >> 3) & 63) / 63;
  const qScale = ((header16 >> 9) & 63) / 63;
  const isLandscape = (header16 >> 15) & 1;
  const lx = Math.max(3, isLandscape ? 7 : header16 & 7);
  const ly = Math.max(3, isLandscape ? header16 & 7 : 7);

  const acStart = 5;
  let acIndex = 0;
  const decodeChannel = (nx: number, ny: number, scale: number): number[] => {
    const ac: number[] = [];
    for (let cy = 0; cy < ny; cy += 1) {
      for (let cx = cy ? 0 : 1; cx * ny < nx * (ny - cy); cx += 1) {
        const byte = hash[acStart + (acIndex >> 1)] ?? 0;
        const nibble = (byte >> ((acIndex & 1) << 2)) & 15;
        acIndex += 1;
        ac.push((nibble / 7.5 - 1) * scale);
      }
    }
    return ac;
  };
  const lAc = decodeChannel(lx, ly, lScale);
  // Boost saturation slightly to compensate for quantization (as the reference decoder does).
  const pAc = decodeChannel(3, 3, pScale * 1.25);
  const qAc = decodeChannel(3, 3, qScale * 1.25);

  const ratio = lx / ly;
  const w = Math.max(1, Math.round(ratio > 1 ? maxEdge : maxEdge * ratio));
  const h = Math.max(1, Math.round(ratio > 1 ? maxEdge / ratio : maxEdge));
  const rgba = new Uint8ClampedArray(new ArrayBuffer(w * h * 4));
  const fx: number[] = [];
  const fy: number[] = [];
  const nFx = Math.max(lx, 3);
  const nFy = Math.max(ly, 3);
  for (let y = 0, i = 0; y < h; y += 1) {
    for (let cy = 0; cy < nFy; cy += 1) fy[cy] = Math.cos((Math.PI / h) * (y + 0.5) * cy);
    for (let x = 0; x < w; x += 1, i += 4) {
      for (let cx = 0; cx < nFx; cx += 1) fx[cx] = Math.cos((Math.PI / w) * (x + 0.5) * cx);
      let l = lDc;
      let p = pDc;
      let q = qDc;
      for (let cy = 0, j = 0; cy < ly; cy += 1) {
        const fy2 = fy[cy] * 2;
        for (let cx = cy ? 0 : 1; cx * ly < lx * (ly - cy); cx += 1, j += 1) {
          l += lAc[j] * fx[cx] * fy2;
        }
      }
      for (let cy = 0, j = 0; cy < 3; cy += 1) {
        const fy2 = fy[cy] * 2;
        for (let cx = cy ? 0 : 1; cx < 3 - cy; cx += 1, j += 1) {
          const f = fx[cx] * fy2;
          p += pAc[j] * f;
          q += qAc[j] * f;
        }
      }
      const b = l - (2 / 3) * p;
      const r = (3 * l - b + q) / 2;
      const g = r - q;
      rgba[i] = 255 * r;
      rgba[i + 1] = 255 * g;
      rgba[i + 2] = 255 * b;
      rgba[i + 3] = 255;
    }
  }
  return { w, h, rgba };
}

/**
 * Data URL of the blurred placeholder for a base64 ThumbHash, or `undefined` when it cannot be
 * decoded (no canvas, malformed hash). Results are cached.
 */
export function thumbHashDataUrl(hashBase64: string | null | undefined): string | undefined {
  if (!hashBase64) return undefined;
  const cached = cache.get(hashBase64);
  if (cached !== undefined) return cached || undefined;
  let url = '';
  const bytes = base64ToBytes(hashBase64);
  const decoded = bytes ? thumbHashToRgba(bytes) : null;
  if (decoded && typeof document !== 'undefined') {
    const canvas = document.createElement('canvas');
    canvas.width = decoded.w;
    canvas.height = decoded.h;
    const ctx = canvas.getContext('2d');
    if (ctx) {
      ctx.putImageData(new ImageData(decoded.rgba, decoded.w, decoded.h), 0, 0);
      url = canvas.toDataURL();
    }
  }
  if (cache.size >= CACHE_LIMIT) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(hashBase64, url);
  return url || undefined;
}

/** Whether a decoded placeholder for this hash is already cached (cheap to show while flinging). */
export function hasCachedThumbHash(hashBase64: string | null | undefined): boolean {
  return Boolean(hashBase64 && cache.has(hashBase64));
}
