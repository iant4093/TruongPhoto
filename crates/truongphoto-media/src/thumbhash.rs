//! ThumbHash encoder: a ~25-byte blurred preview of an image, decoded in the browser
//! (`src/lib/thumbhash.ts`) and shown while the real thumbnail loads.
//!
//! Follows Evan Wallace's ThumbHash format (MIT): average colour plus a few low-frequency DCT
//! terms for luminance (L) and two colour-difference channels (P = yellow-blue, Q = red-green).
//! Photos are opaque, so the alpha channel is never encoded.

use image::{imageops::FilterType, RgbImage};
use std::f32::consts::PI;

/// Largest edge the encoder samples; more pixels add cost without changing the hash.
const MAX_EDGE: u32 = 100;

/// Encodes `rgb` (any size) as an opaque ThumbHash.
pub fn rgb_to_thumbhash(rgb: &RgbImage) -> Vec<u8> {
    let (src_w, src_h) = rgb.dimensions();
    if src_w == 0 || src_h == 0 {
        return Vec::new();
    }
    let scale = (MAX_EDGE as f32 / src_w.max(src_h) as f32).min(1.0);
    let small;
    let img = if scale < 1.0 {
        let w = ((src_w as f32 * scale).round() as u32).max(1);
        let h = ((src_h as f32 * scale).round() as u32).max(1);
        small = image::imageops::resize(rgb, w, h, FilterType::Triangle);
        &small
    } else {
        rgb
    };
    let (w, h) = img.dimensions();
    let n = (w * h) as usize;

    let mut l = Vec::with_capacity(n);
    let mut p = Vec::with_capacity(n);
    let mut q = Vec::with_capacity(n);
    for px in img.pixels() {
        let r = f32::from(px[0]) / 255.0;
        let g = f32::from(px[1]) / 255.0;
        let b = f32::from(px[2]) / 255.0;
        l.push((r + g + b) / 3.0);
        p.push((r + g) / 2.0 - b);
        q.push(r - g);
    }

    let l_limit = 7.0_f32;
    let max_side = w.max(h) as f32;
    let lx = ((l_limit * w as f32 / max_side).round() as u32).max(1);
    let ly = ((l_limit * h as f32 / max_side).round() as u32).max(1);

    let (l_dc, l_ac, l_scale) = encode_channel(&l, w, h, lx.max(3), ly.max(3));
    let (p_dc, p_ac, p_scale) = encode_channel(&p, w, h, 3, 3);
    let (q_dc, q_ac, q_scale) = encode_channel(&q, w, h, 3, 3);

    let is_landscape = w > h;
    let header24: u32 = (63.0 * l_dc).round() as u32
        | (((31.5 + 31.5 * p_dc).round() as u32) << 6)
        | (((31.5 + 31.5 * q_dc).round() as u32) << 12)
        | (((31.0 * l_scale).round() as u32) << 18);
    let header16: u32 = (if is_landscape { ly } else { lx })
        | (((63.0 * p_scale).round() as u32) << 3)
        | (((63.0 * q_scale).round() as u32) << 9)
        | (u32::from(is_landscape) << 15);

    let mut hash = vec![
        (header24 & 255) as u8,
        ((header24 >> 8) & 255) as u8,
        ((header24 >> 16) & 255) as u8,
        (header16 & 255) as u8,
        ((header16 >> 8) & 255) as u8,
    ];
    let ac_start = hash.len();
    for (ac_index, f) in l_ac.iter().chain(&p_ac).chain(&q_ac).enumerate() {
        let slot = ac_start + (ac_index >> 1);
        if slot >= hash.len() {
            hash.push(0);
        }
        hash[slot] |= ((15.0 * f).round() as u8) << ((ac_index & 1) << 2);
    }
    hash
}

/// DCT of one channel: `(dc, normalized ac terms in 0..=1, ac scale)`.
fn encode_channel(channel: &[f32], w: u32, h: u32, nx: u32, ny: u32) -> (f32, Vec<f32>, f32) {
    let mut dc = 0.0;
    let mut ac = Vec::new();
    let mut scale = 0.0_f32;
    let mut fx = vec![0.0_f32; w as usize];
    for cy in 0..ny {
        let mut cx = 0;
        while cx * ny < nx * (ny - cy) {
            for (x, f) in fx.iter_mut().enumerate() {
                *f = (PI / w as f32 * cx as f32 * (x as f32 + 0.5)).cos();
            }
            let mut f = 0.0;
            for y in 0..h {
                let fy = (PI / h as f32 * cy as f32 * (y as f32 + 0.5)).cos();
                let row = &channel[(y * w) as usize..((y + 1) * w) as usize];
                for (v, fxv) in row.iter().zip(&fx) {
                    f += v * fxv * fy;
                }
            }
            f /= (w * h) as f32;
            if cx > 0 || cy > 0 {
                ac.push(f);
                scale = scale.max(f.abs());
            } else {
                dc = f;
            }
            cx += 1;
        }
    }
    if scale > 0.0 {
        for v in &mut ac {
            *v = 0.5 + 0.5 / scale * *v;
        }
    }
    (dc, ac, scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn thumbhash_is_compact_and_encodes_colour_and_orientation() {
        let landscape = RgbImage::from_fn(400, 266, |x, _| {
            if x < 200 {
                Rgb([220, 40, 30])
            } else {
                Rgb([30, 60, 220])
            }
        });
        let hash = rgb_to_thumbhash(&landscape);
        assert!((20..=30).contains(&hash.len()), "len {}", hash.len());
        // Landscape flag set; luminance terms across x = 7.
        assert_eq!(hash[4] >> 7, 1);
        assert_eq!(rgb_to_thumbhash(&landscape), hash, "deterministic");

        let portrait = RgbImage::from_pixel(200, 300, Rgb([128, 128, 128]));
        let p_hash = rgb_to_thumbhash(&portrait);
        assert_eq!(p_hash[4] >> 7, 0);
        // Flat grey: luminance DC ~0.5 (63 * 0.5 = 32), colour-difference DCs ~0 (31.5 -> 32).
        let header24 = u32::from(p_hash[0]) | (u32::from(p_hash[1]) << 8);
        assert!(((header24 & 63) as i32 - 32).abs() <= 1);
        assert!((((header24 >> 6) & 63) as i32 - 32).abs() <= 1);
        assert!(rgb_to_thumbhash(&RgbImage::new(0, 0)).is_empty());
    }
}
