import { describe, expect, it } from 'vitest';
import { thumbHashToRgba } from '../src/lib/thumbhash';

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
    const px = (x: number, y: number) => Array.from(rgba.slice((y * w + x) * 4, (y * w + x) * 4 + 3));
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
