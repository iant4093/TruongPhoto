import { onProfileReset } from './profileCache';

/**
 * ThumbHash decoder (format by Evan Wallace, MIT) for the blurred placeholders shown while
 * timeline thumbnails load. The server encodes opaque photos only (`crates/truongphoto-media/src/thumbhash.rs`).
 */

/** Longest edge of the decoded placeholder; it is stretched with smoothing, so tiny is fine. */
const DECODE_EDGE = 24;
/** Decoded data URLs kept in memory (a few screens of tiles). */
const CACHE_LIMIT = 768;

const cache = new Map<string, string>();
onProfileReset(() => cache.clear());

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

let crcTable: Uint32Array | null = null;

function crc32(bytes: Uint8Array, start: number, end: number): number {
  if (!crcTable) {
    crcTable = new Uint32Array(256);
    for (let n = 0; n < 256; n += 1) {
      let c = n;
      for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      crcTable[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (let i = start; i < end; i += 1) crc = crcTable[(crc ^ bytes[i]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

/**
 * Small opaque RGBA pixels as a PNG data URL, written directly (uncompressed) instead of through
 * a canvas: a canvas and its PNG encoder cost far more per tile, enough to make fast scrolling
 * drop frames and show empty tiles (most of all in Safari's engine on the Mac).
 */
export function rgbaToPngDataUrl(w: number, h: number, rgba: Uint8ClampedArray): string {
  const row = 1 + w * 3;
  const rawLen = row * h;
  if (rawLen > 0xffff) throw new Error('placeholder too large');
  // signature + IHDR (25) + IDAT (12 + zlib 2 + block 5 + raw + adler 4) + IEND (12)
  const idatLen = 2 + 5 + rawLen + 4;
  const out = new Uint8Array(8 + 25 + 12 + idatLen + 12);
  let o = 0;
  const u32 = (v: number) => {
    out[o] = v >>> 24;
    out[o + 1] = (v >>> 16) & 255;
    out[o + 2] = (v >>> 8) & 255;
    out[o + 3] = v & 255;
    o += 4;
  };
  out.set([137, 80, 78, 71, 13, 10, 26, 10], 0);
  o = 8;
  // IHDR: 8-bit RGB, no interlace.
  u32(13);
  const ihdrStart = o;
  out.set([73, 72, 68, 82], o);
  o += 4;
  u32(w);
  u32(h);
  out.set([8, 2, 0, 0, 0], o);
  o += 5;
  u32(crc32(out, ihdrStart, o));
  // IDAT: zlib stream with one stored deflate block.
  u32(idatLen);
  const idatStart = o;
  out.set(
    [
      73,
      68,
      65,
      84,
      0x78,
      0x01,
      1,
      rawLen & 255,
      rawLen >>> 8,
      ~rawLen & 255,
      (~rawLen >>> 8) & 255,
    ],
    o,
  );
  o += 11;
  let a = 1;
  let b = 0;
  for (let y = 0; y < h; y += 1) {
    out[o] = 0; // filter: none
    o += 1;
    a = (a + 0) % 65521;
    b = (b + a) % 65521;
    for (let x = 0, i = y * w * 4; x < w; x += 1, i += 4) {
      for (let c = 0; c < 3; c += 1) {
        const v = rgba[i + c];
        out[o] = v;
        o += 1;
        a = (a + v) % 65521;
        b = (b + a) % 65521;
      }
    }
  }
  u32(((b << 16) | a) >>> 0);
  u32(crc32(out, idatStart, o));
  // IEND
  u32(0);
  const iendStart = o;
  out.set([73, 69, 78, 68], o);
  o += 4;
  u32(crc32(out, iendStart, o));
  let binary = '';
  for (let i = 0; i < out.length; i += 0x2000) {
    binary += String.fromCharCode.apply(null, out.subarray(i, i + 0x2000) as unknown as number[]);
  }
  return `data:image/png;base64,${btoa(binary)}`;
}

/**
 * Data URL of the blurred placeholder for a base64 ThumbHash, or `undefined` when it cannot be
 * decoded (malformed hash). Results are cached.
 */
export function thumbHashDataUrl(hashBase64: string | null | undefined): string | undefined {
  if (!hashBase64) return undefined;
  const cached = cache.get(hashBase64);
  if (cached !== undefined) return cached || undefined;
  let url = '';
  const bytes = base64ToBytes(hashBase64);
  const decoded = bytes ? thumbHashToRgba(bytes) : null;
  if (decoded) {
    try {
      url = rgbaToPngDataUrl(decoded.w, decoded.h, decoded.rgba);
    } catch {
      url = '';
    }
  }
  if (cache.size >= CACHE_LIMIT) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(hashBase64, url);
  return url || undefined;
}
