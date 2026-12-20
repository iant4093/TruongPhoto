import { describe, expect, it } from 'vitest';
import { inflateSync } from 'node:zlib';
import { rgbaToPngDataUrl, thumbHashDataUrl, thumbHashToRgba } from '../src/lib/thumbhash';

describe('thumbHashToRgba', () => {
  it('decodes a server-encoded hash (red left half, blue right half, landscape)', () => {
    // Produced by `rgb_to_thumbhash` in crates/truongphoto-media/src/thumbhash.rs for a 400x266
    // image whose left half is rgb(220, 40, 30) and right half rgb(30, 60, 220).
    const hash = new Uint8Array([
      217, 150, 2, 181, 162, 112, 138, 118, 135, 136, 119, 120, 136, 135, 120, 136, 127, 135, 247,
      136, 136,
    ]);
    const decoded = thumbHashToRgba(hash);
    expect(decoded).not.toBeNull();
    const { w, h, rgba } = decoded!;
    expect(w).toBeGreaterThan(h);
    const px = (x: number, y: number) =>
      Array.from(rgba.slice((y * w + x) * 4, (y * w + x) * 4 + 3));
    const [lr, , lb] = px(2, Math.floor(h / 2));
    const [rr, , rb] = px(w - 3, Math.floor(h / 2));
    expect(lr).toBeGreaterThan(200);
    expect(lb).toBeLessThan(60);
    expect(rb).toBeGreaterThan(200);
    expect(rr).toBeLessThan(60);
  });

  it('rejects hashes that are too short', () => {
    expect(thumbHashToRgba(new Uint8Array([1, 2, 3]))).toBeNull();
  });
});

describe('rgbaToPngDataUrl', () => {
  it('writes a valid PNG without a canvas', () => {
    const w = 3;
    const h = 2;
    const rgba = new Uint8ClampedArray(w * h * 4);
    for (let i = 0; i < w * h; i += 1) rgba.set([i * 40, 255 - i * 40, 7, 255], i * 4);
    const url = rgbaToPngDataUrl(w, h, rgba);
    expect(url.startsWith('data:image/png;base64,')).toBe(true);
    const png = Buffer.from(url.slice('data:image/png;base64,'.length), 'base64');
    expect([...png.subarray(0, 8)]).toEqual([137, 80, 78, 71, 13, 10, 26, 10]);
    expect(png.readUInt32BE(16)).toBe(w);
    expect(png.readUInt32BE(20)).toBe(h);
    const idatLen = png.readUInt32BE(33);
    expect(png.subarray(37, 41).toString('latin1')).toBe('IDAT');
    const raw = inflateSync(png.subarray(41, 41 + idatLen));
    expect(raw.length).toBe(h * (1 + w * 3));
    // Second pixel of the second row, after that row's filter byte.
    const at = 1 + w * 3 + 1 + 1 * 3;
    expect([...raw.subarray(at, at + 3)]).toEqual([160, 95, 7]);
  });

  it('gives tiles a blurred placeholder data URL', () => {
    const hash = Buffer.from([
      217, 150, 2, 181, 162, 112, 138, 118, 135, 136, 119, 120, 136, 135, 120, 136, 127, 135, 247,
      136, 136,
    ]).toString('base64');
    expect(thumbHashDataUrl(hash)).toMatch(/^data:image\/png;base64,/);
  });
});
