use crate::classify::{self, MediaCategory};
use crate::color::{average_rgb, bake_icc_to_srgb, composite_to_rgb, compute_histogram};
use crate::metadata;
use crate::raw;
use crate::video;
use crate::MediaError;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};
use jxl_oxide::JxlImage;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use truongphoto_core::Histogram256;

/// Thumbnail generation result containing oriented pixel dimensions, WebP size, and 64-bit
/// perceptual difference hash (`dhash64`).
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedThumb {
    pub width: u32,
    pub height: u32,
    pub thumb_bytes_len: u64,
    pub dhash64: i64,
    /// Average colour (`0xRRGGBB`) for timeline placeholders.
    pub avg_rgb: u32,
    /// ~25-byte blurred preview (ThumbHash) for timeline placeholders.
    pub thumbhash: Vec<u8>,
    /// Focus/detail score (see [`sharpness_score`]).
    pub sharpness: f32,
}

/// Computes a 64-bit horizontal perceptual difference hash (`dHash`) from an RGB image.
///
/// Resizes to 9x8 grayscale and sets bit `y * 8 + x` when `luma(x, y) > luma(x + 1, y)`.
/// Robust to color grading, exposure push, recompression, and moderate resolution changes.
pub fn compute_dhash64(rgb: &RgbImage) -> i64 {
    let small = image::imageops::resize(rgb, 9, 8, FilterType::Triangle);
    let mut hash: u64 = 0;
    for y in 0..8u32 {
        for x in 0..8u32 {
            let p1 = small.get_pixel(x, y);
            let p2 = small.get_pixel(x + 1, y);
            let l1 =
                (u32::from(p1[0]) * 299 + u32::from(p1[1]) * 587 + u32::from(p1[2]) * 114) / 1000;
            let l2 =
                (u32::from(p2[0]) * 299 + u32::from(p2[1]) * 587 + u32::from(p2[2]) * 114) / 1000;
            if l1 > l2 {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash as i64
}

/// Hamming distance (`0..=64`) between two 64-bit perceptual difference hashes.
pub const fn dhash_hamming_distance(a: i64, b: i64) -> u32 {
    ((a as u64) ^ (b as u64)).count_ones()
}

/// Computes a 64-bit perceptual difference hash from an existing thumbnail/image file on disk.
pub fn compute_dhash64_from_file(path: &Path) -> Option<i64> {
    Some(compute_dhash64(&read_thumbnail_rgb(path)?))
}

fn read_thumbnail_rgb(path: &Path) -> Option<RgbImage> {
    let file = File::open(path).ok()?;
    let reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .ok()?;
    Some(reader.decode().ok()?.into_rgb8())
}

/// Per-thumbnail statistics used by the timeline and the duplicate finder.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbStats {
    /// Average colour (`0xRRGGBB`).
    pub avg_rgb: u32,
    /// ~25-byte blurred preview (ThumbHash).
    pub thumbhash: Vec<u8>,
    /// Focus/detail score (variance of the Laplacian at 400 px); higher is sharper.
    pub sharpness: f32,
}

impl ThumbStats {
    /// Computes the statistics from any decoded image (sharpness is measured at 400 px).
    pub fn from_rgb(rgb: &RgbImage) -> Self {
        Self {
            avg_rgb: average_rgb(rgb),
            thumbhash: crate::thumbhash::rgb_to_thumbhash(rgb),
            sharpness: sharpness_score(rgb),
        }
    }
}

/// The 256-bin RGB + Luma histogram of an existing thumbnail file on disk (the detail panel's
/// histogram; computed when asked rather than stored for every photo).
pub fn histogram_from_file(path: &Path) -> Option<Histogram256> {
    Some(compute_histogram(&read_thumbnail_rgb(path)?))
}

/// Statistics of an existing thumbnail file on disk.
pub fn thumb_stats_from_file(path: &Path) -> Option<ThumbStats> {
    Some(ThumbStats::from_rgb(&read_thumbnail_rgb(path)?))
}

/// An older library may already have the colour and ThumbHash. In that case
/// score the image without regenerating either placeholder.
pub fn thumb_sharpness_from_file(path: &Path) -> Option<f32> {
    Some(sharpness_score(&read_thumbnail_rgb(path)?))
}

/// Edge size at which sharpness is measured, so scores compare across source resolutions.
const SHARPNESS_EDGE: u32 = 400;

/// Focus/detail score: variance of the 4-neighbour Laplacian of the luma at 400 px.
/// Blurry or missed-focus frames score low; within a burst the sharpest frame scores highest.
pub fn sharpness_score(rgb: &RgbImage) -> f32 {
    let (w0, h0) = rgb.dimensions();
    if w0 < 3 || h0 < 3 {
        return 0.0;
    }
    let scale = (SHARPNESS_EDGE as f32 / w0.max(h0) as f32).min(1.0);
    let resized;
    let img = if scale < 1.0 {
        let w = ((w0 as f32 * scale).round() as u32).max(3);
        let h = ((h0 as f32 * scale).round() as u32).max(3);
        resized = image::imageops::resize(rgb, w, h, FilterType::Triangle);
        &resized
    } else {
        rgb
    };
    // The Laplacian only needs the current row and its two neighbours.
    // Reuse three rows (4.7 KiB), even for a square photo at the full 400 px.
    let width = img.width() as usize;
    let mut lines = [[0.0_f32; SHARPNESS_EDGE as usize]; 3];
    let (mut sum, mut sum_sq, mut n) = (0.0f64, 0.0f64, 0u64);
    for (y, pixels) in img.as_raw().chunks_exact(width * 3).enumerate() {
        let row = &mut lines[y % 3];
        for (value, p) in row.iter_mut().zip(pixels.chunks_exact(3)) {
            *value = 0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2]);
        }
        if y < 2 {
            continue;
        }
        let top = &lines[(y - 2) % 3];
        let middle = &lines[(y - 1) % 3];
        let bottom = &lines[y % 3];
        for x in 1..width - 1 {
            let lap = top[x] + bottom[x] + middle[x - 1] + middle[x + 1] - 4.0 * middle[x];
            let v = f64::from(lap);
            sum += v;
            sum_sq += v * v;
            n += 1;
        }
    }
    if n == 0 {
        return 0.0;
    }
    let mean = sum / n as f64;
    ((sum_sq / n as f64) - mean * mean).max(0.0) as f32
}

fn decode_standard_image_reader(
    reader: ImageReader<BufReader<File>>,
) -> Result<RgbImage, MediaError> {
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| MediaError::Decode(format!("image decoder init failed: {e}")))?;

    let orientation = decoder.orientation().ok();
    let icc_profile = decoder.icc_profile().ok().flatten();

    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| MediaError::Decode(format!("image decode failed: {e}")))?;

    if let Some(orient) = orientation {
        dyn_img.apply_orientation(orient);
    }

    let mut rgb = composite_to_rgb(dyn_img);
    if let Some(icc) = icc_profile.as_deref() {
        if !icc.is_empty() {
            if let Err(err) = bake_icc_to_srgb(rgb.as_mut(), icc) {
                tracing::debug!(error = %err, "skipping non-RGB or unsupported ICC profile bake");
            }
        }
    }
    Ok(rgb)
}

fn decode_jxl_to_srgb(path: &Path) -> Result<RgbImage, MediaError> {
    let image = JxlImage::builder()
        .open(path)
        .map_err(|e| MediaError::Decode(format!("JXL open failed: {e}")))?;
    let icc = image.original_icc().map(|b| b.to_vec());
    let render = image
        .render_frame(0)
        .map_err(|e| MediaError::Decode(format!("JXL render failed: {e}")))?;

    let mut stream = render.stream_no_alpha();
    let width = stream.width();
    let height = stream.height();
    let channels = stream.channels() as usize;

    const MAX_DECODE_PIXELS: usize = 150_000_000;
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| MediaError::Decode("JXL dimensions overflow".to_string()))?;
    if pixel_count == 0 || pixel_count > MAX_DECODE_PIXELS {
        return Err(MediaError::Decode(format!(
            "JXL dimensions {width}x{height} exceed safety limit"
        )));
    }
    let sample_len = pixel_count
        .checked_mul(channels)
        .ok_or_else(|| MediaError::Decode("JXL buffer length overflow".to_string()))?;

    let mut raw_samples = vec![0u8; sample_len];
    stream.write_to_buffer(&mut raw_samples);

    let mut rgb_bytes = if channels == 3 {
        raw_samples
    } else if channels == 1 {
        let mut expanded = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for g in raw_samples {
            expanded.extend_from_slice(&[g, g, g]);
        }
        expanded
    } else if channels >= 4 {
        let mut dropped = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for chunk in raw_samples.chunks_exact(channels) {
            dropped.extend_from_slice(&[chunk[0], chunk[1], chunk[2]]);
        }
        dropped
    } else {
        return Err(MediaError::Decode(format!(
            "unsupported JXL channel count {channels}"
        )));
    };

    if let Some(icc_bytes) = icc.as_deref() {
        if !icc_bytes.is_empty() {
            let _ = bake_icc_to_srgb(&mut rgb_bytes, icc_bytes);
        }
    }

    RgbImage::from_raw(width, height, rgb_bytes)
        .ok_or_else(|| MediaError::Decode("JXL buffer size mismatch".to_string()))
}

/// Largest PNG accepted from ffmpeg's fallback decode (room for an 8-bit 48+ MP photo).
const FFMPEG_PNG_MAX_BYTES: usize = 256 * 1024 * 1024;

fn decode_via_ffmpeg_png(path: &Path) -> Result<RgbImage, MediaError> {
    decode_via_ffmpeg_png_max_edge(path, None)
}

/// Decodes through ffmpeg, letting ffmpeg shrink the image to a long edge of at most `max_edge`
/// (never enlarging) so a full-size PNG is not encoded and piped just to be reduced.
fn decode_via_ffmpeg_png_max_edge(
    path: &Path,
    max_edge: Option<u32>,
) -> Result<RgbImage, MediaError> {
    let ffmpeg = video::video_capabilities()
        .ffmpeg_path
        .as_deref()
        .ok_or_else(|| MediaError::ExternalTool {
            tool: "ffmpeg",
            message: "ffmpeg executable not found for fallback decode".to_string(),
        })?;
    let mut cmd = std::process::Command::new(ffmpeg);
    video::hide_console_window(&mut cmd);
    cmd.args(["-v", "error", "-i"]).arg(path);
    if let Some(edge) = max_edge {
        cmd.arg("-vf").arg(format!(
            "scale=w='min(iw,{edge})':h='min(ih,{edge})':force_original_aspect_ratio=decrease"
        ));
    }
    cmd.args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"]);
    // A full-resolution PNG of a 24-48 MP HEIC is 50-150 MB; the default 64 MB stdout cap would
    // cut it off and the decode would fail.
    let out = truongphoto_core::process::run_command_with_timeout_capped(
        &mut cmd,
        std::time::Duration::from_secs(30),
        FFMPEG_PNG_MAX_BYTES,
    )?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(MediaError::ExternalTool {
            tool: "ffmpeg",
            message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    if out.stdout.len() >= FFMPEG_PNG_MAX_BYTES {
        return Err(MediaError::Decode(
            "ffmpeg PNG fallback output too large".to_string(),
        ));
    }
    decode_png_bytes_to_srgb(&out.stdout)
}

/// Decodes ffmpeg's PNG output, converting it to sRGB with the colour profile ffmpeg carried
/// over from the source (iPhone HEICs are Display P3). HEIC and AVIF are decoded this way on
/// Windows; without it their colours come out duller than on a Mac, where sips converts them.
fn decode_png_bytes_to_srgb(png: &[u8]) -> Result<RgbImage, MediaError> {
    let decode_err = |e: image::ImageError| {
        MediaError::Decode(format!("ffmpeg PNG fallback decode failed: {e}"))
    };
    let mut decoder = ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png)
        .into_decoder()
        .map_err(decode_err)?;
    let icc = decoder.icc_profile().ok().flatten();
    let dyn_img = DynamicImage::from_decoder(decoder).map_err(decode_err)?;
    let mut rgb = composite_to_rgb(dyn_img);
    if let Some(icc_bytes) = icc.as_deref() {
        let _ = bake_icc_to_srgb(rgb.as_mut(), icc_bytes);
    }
    Ok(rgb)
}

pub(crate) fn decode_jpeg_bytes_with_exif_and_icc(
    jpeg_bytes: &[u8],
    fallback_orientation: Option<image::metadata::Orientation>,
) -> Result<RgbImage, MediaError> {
    let cursor_reader = ImageReader::new(std::io::Cursor::new(jpeg_bytes))
        .with_guessed_format()
        .map_err(|e| MediaError::Decode(format!("JPEG reader init failed: {e}")))?;
    let mut decoder = cursor_reader
        .into_decoder()
        .map_err(|e| MediaError::Decode(format!("JPEG decoder init failed: {e}")))?;
    let embedded_orient = decoder.orientation().ok();
    let icc = decoder.icc_profile().ok().flatten();
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| MediaError::Decode(format!("JPEG pixel decode failed: {e}")))?;
    // `image::ImageDecoder::orientation()` returns `Ok(Orientation::NoTransforms)` when a JPEG
    // omits EXIF Orientation (common for Canon CR3/Sony ARW embedded previews), so treat
    // `NoTransforms` as absent and apply the outer RAW container's EXIF orientation instead.
    let effective_orient = match embedded_orient {
        Some(o) if o != image::metadata::Orientation::NoTransforms => Some(o),
        _ => fallback_orientation,
    };
    if let Some(orient) = effective_orient {
        dyn_img.apply_orientation(orient);
    }
    let mut rgb = composite_to_rgb(dyn_img);
    if let Some(icc_bytes) = icc.as_deref() {
        let _ = bake_icc_to_srgb(rgb.as_mut(), icc_bytes);
    }
    Ok(rgb)
}

pub(crate) fn exif_orientation_from_file(path: &Path) -> Option<image::metadata::Orientation> {
    let mut parser = nom_exif::MediaParser::new();
    let ms = nom_exif::MediaSource::open(path).ok()?;
    let iter = parser.parse_exif(ms).ok()?;
    let exif: nom_exif::Exif = iter.into();
    let raw_val = match exif.get(nom_exif::ExifTag::Orientation)? {
        nom_exif::EntryValue::U16(v) => *v as u8,
        nom_exif::EntryValue::U8(v) => *v,
        nom_exif::EntryValue::U32(v) => u8::try_from(*v).ok()?,
        nom_exif::EntryValue::U16Array(arr) => {
            arr.first().copied().and_then(|v| u8::try_from(v).ok())?
        }
        nom_exif::EntryValue::U32Array(arr) => {
            arr.first().copied().and_then(|v| u8::try_from(v).ok())?
        }
        _ => return None,
    };
    image::metadata::Orientation::from_exif(raw_val)
}

fn decode_heic_or_avif_to_srgb(path: &Path) -> Result<RgbImage, MediaError> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(jpeg_bytes) = raw::sips_convert_to_jpeg(path, 92) {
            let fallback = exif_orientation_from_file(path);
            if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&jpeg_bytes, fallback) {
                return Ok(rgb);
            }
        }
    }

    decode_via_ffmpeg_png(path)
}

fn decode_raw_preview_to_srgb(path: &Path) -> Result<RgbImage, MediaError> {
    if let Some((rgb, _)) = raw::canon::hdr(path, 0) {
        return Ok(rgb);
    }
    let outer_orient = exif_orientation_from_file(path);
    if let Some(jpeg_bytes) = raw::extract_embedded_raw_jpeg(path) {
        if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&jpeg_bytes, outer_orient) {
            return Ok(rgb);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(jpeg_bytes) = raw::sips_convert_to_jpeg(path, 92) {
            if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&jpeg_bytes, outer_orient) {
                return Ok(rgb);
            }
        }
    }

    if let Some(jpeg_bytes) = raw::try_libraw_demosaic_jpeg(path) {
        // LibRaw's `dcraw_process` already applies EXIF orientation to the output RGB pixels;
        // do not pass `outer_orient` or portrait RAWs would be rotated twice.
        if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&jpeg_bytes, None) {
            return Ok(rgb);
        }
    }

    decode_via_ffmpeg_png(path)
}

fn decode_livp_to_srgb(path: &Path) -> Result<RgbImage, MediaError> {
    let entries = metadata::inspect_livp(path)?;
    let bytes = metadata::extract_livp_entry_bytes(path, &entries.still_entry)?;
    let ext = classify::normalized_extension(Path::new(&entries.still_entry)).unwrap_or_default();

    if classify::is_heic_extension(&ext) || ext == "jxl" || classify::is_raw_extension(&ext) {
        let mut tmp = tempfile::Builder::new()
            .prefix("tp_livp_")
            .suffix(&format!(".{ext}"))
            .tempfile()?;
        std::io::Write::write_all(&mut tmp, &bytes)?;
        std::io::Write::flush(&mut tmp)?;
        // Close the open write handle before spawning external decoders (required on Windows).
        let tmp_path = tmp.into_temp_path();
        return decode_image_to_srgb(&tmp_path);
    }

    let reader = ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| MediaError::Decode(format!("livp still format guess failed: {e}")))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| MediaError::Decode(format!("livp still decoder failed: {e}")))?;
    let orientation = decoder.orientation().ok();
    let icc = decoder.icc_profile().ok().flatten();
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| MediaError::Decode(format!("livp still decode failed: {e}")))?;
    if let Some(orient) = orientation {
        dyn_img.apply_orientation(orient);
    }
    let mut rgb = composite_to_rgb(dyn_img);
    if let Some(icc_bytes) = icc.as_deref() {
        let _ = bake_icc_to_srgb(rgb.as_mut(), icc_bytes);
    }
    Ok(rgb)
}

/// Decodes any supported photo, RAW, `.livp`, or video poster frame into an oriented, sRGB-baked `RgbImage`.
pub fn decode_image_to_srgb(path: &Path) -> Result<RgbImage, MediaError> {
    let category = classify::classify_path(path)
        .ok_or_else(|| MediaError::UnsupportedFormat(path.display().to_string()))?;
    let ext = classify::normalized_extension(path).unwrap_or_default();

    match category {
        MediaCategory::Video => video::extract_video_poster_frame(path),
        MediaCategory::Livp => decode_livp_to_srgb(path),
        MediaCategory::Raw => decode_raw_preview_to_srgb(path),
        MediaCategory::Photo => {
            if ext == "jxl" {
                decode_jxl_to_srgb(path)
            } else if classify::is_heic_extension(&ext) || ext == "avif" {
                // The image crate here has no AVIF decoder: AVIF goes the HEIC way (sips on a
                // Mac, whose ffmpeg has no AV1 software decoder; ffmpeg elsewhere).
                decode_heic_or_avif_to_srgb(path)
            } else {
                let file = File::open(path)?;
                let reader = ImageReader::new(BufReader::new(file))
                    .with_guessed_format()
                    .map_err(|e| MediaError::Decode(format!("format guess failed: {e}")))?;
                decode_standard_image_reader(reader)
            }
        }
    }
}

/// Resizes `rgb` proportionally if its longest edge exceeds `max_edge` and encodes lossy WebP.
pub fn encode_webp_resized(
    rgb: &RgbImage,
    max_edge: u32,
    quality: f32,
) -> Result<Vec<u8>, MediaError> {
    encode_webp_resized_with(rgb, max_edge, quality, None)
}

/// Like [`encode_webp_resized`], optionally with a faster WebP encoder `method` (0 fastest -
/// 6 smallest; the library default is 4).
fn encode_webp_resized_with(
    rgb: &RgbImage,
    max_edge: u32,
    quality: f32,
    method: Option<i32>,
) -> Result<Vec<u8>, MediaError> {
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return Err(MediaError::Decode(
            "cannot encode empty image to WebP".to_string(),
        ));
    }

    let max_dim = w.max(h);
    let owned_resized: RgbImage;
    let target: &RgbImage = if max_edge > 0 && max_dim > max_edge {
        let scale = (max_edge as f64) / (max_dim as f64);
        let new_w = ((w as f64) * scale).round().max(1.0) as u32;
        let new_h = ((h as f64) * scale).round().max(1.0) as u32;
        owned_resized = if scale < 0.5 {
            // Big reductions (24 MP -> 2048 px): area averaging is ~8x faster than Lanczos3 and
            // differs by ~1.4/255 per channel on average, which is invisible at viewing size.
            image::imageops::thumbnail(rgb, new_w, new_h)
        } else {
            image::imageops::resize(rgb, new_w, new_h, FilterType::Lanczos3)
        };
        &owned_resized
    } else {
        rgb
    };

    let encoder = webp::Encoder::from_rgb(target.as_raw(), target.width(), target.height());
    let webp_mem = match method {
        Some(method) => {
            let mut config = webp::WebPConfig::new()
                .map_err(|()| MediaError::Decode("WebP encoder config failed".to_string()))?;
            config.quality = quality;
            config.method = method;
            encoder
                .encode_advanced(&config)
                .map_err(|e| MediaError::Decode(format!("WebP encoding failed: {e:?}")))?
        }
        None => encoder.encode(quality),
    };
    Ok(webp_mem.to_vec())
}

fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<(), MediaError> {
    truongphoto_core::process::atomic_write_bytes(dest, bytes).map_err(MediaError::Io)
}

/// Long edge of the persisted timeline thumbnail.
const THUMB_MAX_EDGE: u32 = 400;
/// Long edge that thumbnail analysis (histogram, dHash, final resize) works from. Twice the
/// thumbnail keeps Lanczos3 sharpness while avoiding filters over 20-50 MP originals.
const THUMB_WORK_EDGE: u32 = THUMB_MAX_EDGE * 2;

/// Shrinks `rgb` so its long edge is at most `max_edge` using fast area averaging.
///
/// A Lanczos3 resize straight from a 32 MP photo to 400 px evaluates ~100-tap filters for every
/// source pixel; averaging down first is ~10x cheaper and visually identical at thumbnail size.
pub fn reduce_to_max_edge(rgb: RgbImage, max_edge: u32) -> RgbImage {
    let (w, h) = rgb.dimensions();
    let long = w.max(h);
    if max_edge == 0 || long <= max_edge {
        return rgb;
    }
    let scale = f64::from(max_edge) / f64::from(long);
    let nw = ((f64::from(w) * scale).round() as u32).max(1);
    let nh = ((f64::from(h) * scale).round() as u32).max(1);
    image::imageops::thumbnail(&rgb, nw, nh)
}

/// Decodes `src` at a working resolution of at most `max_edge` on the long side, returning the
/// oriented sRGB image and the dimensions of the full-size source.
///
/// RAW files use the smallest embedded preview that is at least `max_edge` wide, read from the
/// head of the file only (e.g. Canon CR3 `PRVW` 1620 px). Everything else decodes normally and is
/// then reduced with fast area averaging. Use this instead of [`decode_image_to_srgb`] whenever
/// the full resolution is not needed (thumbnails, AI analysis).
pub fn decode_image_max_edge(
    src: &Path,
    max_edge: u32,
) -> Result<(RgbImage, (u32, u32)), MediaError> {
    if classify::classify_path(src) == Some(MediaCategory::Raw) {
        if let Some((rgb, dims)) = raw::canon::hdr(src, max_edge) {
            return Ok((reduce_to_max_edge(rgb, max_edge), dims));
        }
        if let Some(preview) = raw::extract_raw_preview_for_size(src, max_edge) {
            let outer_orient = exif_orientation_from_file(src);
            if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&preview.jpeg, outer_orient) {
                // Report the largest preview's size, rotated like the decoded image.
                let (lw, lh) = preview.largest_dims;
                let rotated = (rgb.width() > rgb.height()) != (preview.width > preview.height);
                let dims = if rotated { (lh, lw) } else { (lw, lh) };
                return Ok((reduce_to_max_edge(rgb, max_edge), dims));
            }
        }
    }
    if let Some(reduced) = decode_reduced_heic_or_avif(src, max_edge) {
        return Ok(reduced);
    }
    let rgb = decode_image_to_srgb(src)?;
    let dims = rgb.dimensions();
    Ok((reduce_to_max_edge(rgb, max_edge), dims))
}

/// Set once ffmpeg here cannot shrink while decoding (e.g. builds that assemble tiled HEIC in
/// their own filter graph), so later files skip straight to the full decode.
static FFMPEG_SCALED_DECODE_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// HEIC and AVIF decoded with a long edge of at most `max_edge`, with the full-size dimensions
/// confirmed. Returns `None` to use the full decode instead (other formats, or when the
/// full-size dimensions cannot be confirmed).
fn decode_reduced_heic_or_avif(src: &Path, max_edge: u32) -> Option<(RgbImage, (u32, u32))> {
    let (rgb, known_dims) = decode_heic_or_avif_at_max_edge(src, max_edge)?;
    let dims = match known_dims {
        Some(dims) => dims,
        None => full_size_of_reduced(rgb.dimensions(), max_edge, || {
            let mut candidates = heif_ispe_dims(src);
            candidates.extend(exif_pixel_dims(src));
            candidates
        })?,
    };
    Some((rgb, dims))
}

/// HEIC and AVIF are decoded by sips (macOS) or ffmpeg, which can shrink the image themselves:
/// far cheaper than writing a 12-48 MP intermediate only to reduce it. Returns the image with
/// its long edge at most `max_edge`, and the full-size dimensions when they are already known
/// (a full decode was needed), or `None` for other formats or when the decoder failed.
fn decode_heic_or_avif_at_max_edge(
    src: &Path,
    max_edge: u32,
) -> Option<(RgbImage, Option<(u32, u32)>)> {
    if max_edge == 0 || classify::classify_path(src) != Some(MediaCategory::Photo) {
        return None;
    }
    let ext = classify::normalized_extension(src).unwrap_or_default();
    let heic = classify::is_heic_extension(&ext);
    if !heic && ext != "avif" {
        return None;
    }
    #[cfg(target_os = "macos")]
    let mut rgb = raw::sips_convert_to_jpeg_max_edge(src, 92, Some(max_edge))
        .ok()
        .and_then(|jpeg| {
            decode_jpeg_bytes_with_exif_and_icc(&jpeg, exif_orientation_from_file(src)).ok()
        });
    #[cfg(not(target_os = "macos"))]
    let mut rgb: Option<RgbImage> = None;
    // On macOS a file that sips cannot read goes through the usual full decode.
    if rgb.is_none()
        && cfg!(not(target_os = "macos"))
        && !FFMPEG_SCALED_DECODE_FAILED.load(std::sync::atomic::Ordering::Relaxed)
    {
        match decode_via_ffmpeg_png_max_edge(src, Some(max_edge)) {
            Ok(decoded) => rgb = Some(decoded),
            Err(_) => {
                // Stop asking ffmpeg to shrink only if the plain decode works where that failed.
                let full = decode_via_ffmpeg_png(src).ok()?;
                FFMPEG_SCALED_DECODE_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
                let dims = full.dimensions();
                return Some((reduce_to_max_edge(full, max_edge), Some(dims)));
            }
        }
    }
    Some((reduce_to_max_edge(rgb?, max_edge), None))
}

/// Full-size dimensions of an image that was decoded with its long edge capped at `max_edge`:
/// the decoded size when it was smaller than the cap, otherwise the largest of the recorded
/// sizes (oriented like the decoded image) that has the decoded image's shape.
fn full_size_of_reduced(
    (w, h): (u32, u32),
    max_edge: u32,
    recorded_dims: impl FnOnce() -> Vec<(u32, u32)>,
) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    if w.max(h) < max_edge {
        return Some((w, h));
    }
    let decoded = f64::from(w) / f64::from(h);
    recorded_dims()
        .into_iter()
        .filter(|&(rw, rh)| rw > 0 && rh > 0)
        .map(|(rw, rh)| {
            if (rw >= rh) == (w >= h) {
                (rw, rh)
            } else {
                (rh, rw)
            }
        })
        .filter(|&(rw, rh)| {
            let recorded = f64::from(rw) / f64::from(rh);
            rw.max(rh) >= max_edge && (decoded - recorded).abs() <= recorded * 0.01
        })
        .max_by_key(|&(rw, rh)| u64::from(rw) * u64::from(rh))
}

/// Image sizes recorded in a HEIF/AVIF file's `ispe` boxes (the full image, its tiles and its
/// thumbnails), read from the head of the file where the metadata lives.
fn heif_ispe_dims(path: &Path) -> Vec<(u32, u32)> {
    use std::io::Read;
    let mut head = Vec::new();
    if File::open(path)
        .and_then(|f| f.take(512 * 1024).read_to_end(&mut head))
        .is_err()
    {
        return Vec::new();
    }
    let be32 = |at: usize| -> Option<u32> {
        let bytes = head.get(at..at + 4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    // Box layout: size (20) | "ispe" | version + flags (0) | width | height.
    head.windows(4)
        .enumerate()
        .filter(|&(i, tag)| tag == b"ispe" && i >= 4)
        .filter_map(|(i, _)| {
            (be32(i - 4)? == 20 && be32(i + 4)? == 0).then_some((be32(i + 8)?, be32(i + 12)?))
        })
        .collect()
}

fn exif_pixel_dims(path: &Path) -> Option<(u32, u32)> {
    let mut parser = nom_exif::MediaParser::new();
    let ms = nom_exif::MediaSource::open(path).ok()?;
    let iter = parser.parse_exif(ms).ok()?;
    let exif: nom_exif::Exif = iter.into();
    let w = metadata::entry_as_u32(&exif, nom_exif::ExifTag::ExifImageWidth)?;
    let h = metadata::entry_as_u32(&exif, nom_exif::ExifTag::ExifImageHeight)?;
    Some((w, h))
}

/// Generates a persistent 400px lossy WebP (Q80) thumbnail atomically and computes its dHash and
/// placeholder statistics. `width`/`height` report the full-size source dimensions.
pub fn generate_thumb_and_histogram(
    src: &Path,
    thumb_out: &Path,
) -> Result<GeneratedThumb, MediaError> {
    let (work, (width, height)) = decode_image_max_edge(src, THUMB_WORK_EDGE)?;
    let dhash64 = compute_dhash64(&work);
    let avg_rgb = average_rgb(&work);
    let thumbhash = crate::thumbhash::rgb_to_thumbhash(&work);
    let sharpness = sharpness_score(&work);
    let webp_bytes = encode_webp_resized(&work, THUMB_MAX_EDGE, 80.0)?;
    atomic_write_bytes(thumb_out, &webp_bytes)?;
    Ok(GeneratedThumb {
        width,
        height,
        thumb_bytes_len: webp_bytes.len() as u64,
        dhash64,
        avg_rgb,
        thumbhash,
        sharpness,
    })
}

/// Decodes `src` for a preview with a long edge of `max_edge`, without decoding more than that
/// needs: RAW files use an embedded preview of at least that size read from the head of the
/// file, HEIC and AVIF are shrunk by their decoder. The result may still be larger than
/// `max_edge` (the WebP encoder resizes it).
fn decode_image_for_preview(src: &Path, max_edge: u32) -> Result<RgbImage, MediaError> {
    if max_edge > 0 && classify::classify_path(src) == Some(MediaCategory::Raw) {
        if let Some((rgb, _)) = raw::canon::hdr(src, max_edge) {
            return Ok(rgb);
        }
        if let Some(preview) = raw::extract_raw_preview_for_size(src, max_edge) {
            let outer_orient = exif_orientation_from_file(src);
            if let Ok(rgb) = decode_jpeg_bytes_with_exif_and_icc(&preview.jpeg, outer_orient) {
                return Ok(rgb);
            }
        }
    }
    if let Some((rgb, _)) = decode_heic_or_avif_at_max_edge(src, max_edge) {
        return Ok(rgb);
    }
    decode_image_to_srgb(src)
}

/// Generates a lossy WebP (Q85) lightbox preview capped at `max_edge` atomically, returning written byte length.
pub fn generate_preview_webp(
    src: &Path,
    preview_out: &Path,
    max_edge: u32,
) -> Result<u64, MediaError> {
    let rgb = decode_image_for_preview(src, max_edge)?;
    // Encoder method 2 is ~2x faster than the default for ~3% larger previews; previews are
    // made while someone waits to see the photo.
    let webp_bytes = encode_webp_resized_with(&rgb, max_edge, 85.0, Some(2))?;
    atomic_write_bytes(preview_out, &webp_bytes)?;
    Ok(webp_bytes.len() as u64)
}

/// Converts a still that browsers can't show (HEIC, TIFF, JPEG XL, ...) to a JPEG at its full
/// resolution, oriented and in sRGB, for zooming in the viewer.
pub fn full_size_jpeg(src: &Path) -> Result<Vec<u8>, MediaError> {
    let rgb = decode_image_to_srgb(src)?;
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| MediaError::Decode(format!("full-size JPEG encode failed: {e}")))?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    #[test]
    fn ffmpeg_png_output_is_converted_from_its_colour_profile() {
        use image::ImageEncoder;
        let png_with = |icc: Option<Vec<u8>>| {
            let pixels = [200u8, 100, 50].repeat(4 * 4);
            let mut out = Vec::new();
            let mut enc = image::codecs::png::PngEncoder::new(&mut out);
            if let Some(icc) = icc {
                enc.set_icc_profile(icc).expect("PNG takes an ICC profile");
            }
            enc.write_image(&pixels, 4, 4, image::ExtendedColorType::Rgb8)
                .expect("encode PNG");
            out
        };
        let plain = decode_png_bytes_to_srgb(&png_with(None)).expect("decode");
        assert_eq!(plain.get_pixel(0, 0).0, [200, 100, 50]);

        let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
        let converted = decode_png_bytes_to_srgb(&png_with(Some(p3))).expect("decode");
        let [r, g, b] = converted.get_pixel(0, 0).0;
        // Display P3 orange is more saturated than the same numbers in sRGB.
        assert!(r > 200 && g < 100 && b < 50, "{r} {g} {b}");
    }

    #[test]
    fn reduced_decode_reports_the_full_size() {
        // Smaller than the cap: decoded as is.
        assert_eq!(
            full_size_of_reduced((600, 400), 800, Vec::new),
            Some((600, 400))
        );
        // Shrunk: the largest recorded size with the same shape, turned like the decoded image.
        let recorded = || vec![(512, 512), (4032, 3024), (320, 240), (99_999, 3)];
        assert_eq!(
            full_size_of_reduced((800, 600), 800, recorded),
            Some((4032, 3024))
        );
        assert_eq!(
            full_size_of_reduced((600, 800), 800, recorded),
            Some((3024, 4032))
        );
        // Nothing recorded that fits: unknown, so the caller decodes in full.
        assert_eq!(full_size_of_reduced((800, 450), 800, recorded), None);
        assert_eq!(full_size_of_reduced((800, 600), 800, Vec::new), None);
    }

    #[test]
    fn avif_is_shrunk_by_ffmpeg_and_reports_its_full_size() {
        let Some(ffmpeg) = video::video_capabilities().ffmpeg_path.clone() else {
            return;
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let src = dir.path().join("wide.avif");
        let made = std::process::Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=3000x2000",
            ])
            .args([
                "-frames:v",
                "1",
                "-c:v",
                "libaom-av1",
                "-still-picture",
                "1",
            ])
            .args(["-cpu-used", "8"])
            .arg(&src)
            .status();
        if !made.is_ok_and(|status| status.success()) {
            return; // This ffmpeg cannot write AVIF.
        }
        let (rgb, dims) = decode_image_max_edge(&src, 800).expect("decode AVIF");
        assert_eq!(dims, (3000, 2000));
        assert_eq!(rgb.dimensions(), (800, 533));
    }

    #[test]
    fn rolling_sharpness_matches_a_full_luma_image() {
        for (w, h) in [(1, 7), (3, 3), (17, 4), (5, 301), (400, 400), (399, 238)] {
            let rgb = RgbImage::from_fn(w, h, |x, y| {
                image::Rgb([(x * 73 + y * 5) as u8, (y * 29) as u8, (x + y * 91) as u8])
            });
            let light = |x, y| {
                let p = rgb.get_pixel(x, y);
                0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
            };
            let (mut sum, mut squares, mut count) = (0.0, 0.0, 0.0);
            for y in 1..h - 1 {
                for x in 1..w - 1 {
                    let v = f64::from(
                        light(x, y - 1) + light(x, y + 1) + light(x - 1, y) + light(x + 1, y)
                            - 4.0 * light(x, y),
                    );
                    sum += v;
                    squares += v * v;
                    count += 1.0;
                }
            }
            let mean = sum / count;
            let expected = if count == 0.0 {
                0.0
            } else {
                (squares / count - mean * mean).max(0.0) as f32
            };
            assert_eq!(sharpness_score(&rgb), expected, "{w}x{h}");
        }
        let dir = tempfile::tempdir().unwrap();
        let thumb = dir.path().join("small.png");
        RgbImage::from_fn(720, 720, |x, y| {
            image::Rgb([x as u8, y as u8, (x * y) as u8])
        })
        .save(&thumb)
        .unwrap();
        assert_eq!(
            thumb_sharpness_from_file(&thumb).unwrap(),
            thumb_stats_from_file(&thumb).unwrap().sharpness
        );
    }

    #[test]
    fn sharpness_score_ranks_detailed_images_above_blurred_copies() {
        let sharp = RgbImage::from_fn(800, 600, |x, y| {
            let v = if (x / 4 + y / 4) % 2 == 0 { 230 } else { 20 };
            image::Rgb([v, v, v])
        });
        let blurred = image::imageops::blur(&sharp, 3.0);
        let flat = RgbImage::from_pixel(800, 600, image::Rgb([90, 90, 90]));
        let (s, b, f) = (
            sharpness_score(&sharp),
            sharpness_score(&blurred),
            sharpness_score(&flat),
        );
        assert!(s > b * 4.0, "sharp {s} blurred {b}");
        assert!(b > f, "blurred {b} flat {f}");
        assert_eq!(f, 0.0);
    }

    #[test]
    fn jpeg_without_exif_orientation_applies_outer_raw_fallback_orientation() {
        // Landscape 40x20 JPEG with NO EXIF orientation tag (like Canon CR3 embedded previews)
        let img = RgbImage::from_pixel(40, 20, image::Rgb([100, 150, 200]));
        let mut jpeg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 90);
        enc.encode(img.as_raw(), 40, 20, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");

        // Outer CR3 container has EXIF Orientation = 8 (Rotate270) -> output must be portrait 20x40!
        let fallback = image::metadata::Orientation::from_exif(8);
        let decoded = decode_jpeg_bytes_with_exif_and_icc(&jpeg, fallback).expect("decode jpeg");
        assert_eq!(decoded.dimensions(), (20, 40));

        // Without fallback orientation, landscape stays 40x20
        let decoded_no_fb = decode_jpeg_bytes_with_exif_and_icc(&jpeg, None).expect("decode jpeg");
        assert_eq!(decoded_no_fb.dimensions(), (40, 20));
    }

    #[test]
    fn raw_preview_comes_from_an_embedded_preview_at_least_as_large() {
        let jpeg_of = |w: u32, h: u32, rgb: [u8; 3]| {
            let img = RgbImage::from_pixel(w, h, image::Rgb(rgb));
            let mut out = Vec::new();
            JpegEncoder::new_with_quality(&mut out, 90)
                .encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
                .expect("encode jpeg");
            out
        };
        // A stand-in RAW: some header bytes, a small thumbnail and a large preview.
        let mut raw = b"II*\0 not a real raw file ".to_vec();
        raw.extend(jpeg_of(320, 213, [0, 0, 255]));
        raw.extend(jpeg_of(3000, 2000, [255, 0, 0]));
        let dir = tempfile::tempdir().expect("temp dir");
        let src = dir.path().join("photo.cr2");
        std::fs::write(&src, &raw).expect("write raw");
        let out = dir.path().join("preview.webp");
        generate_preview_webp(&src, &out, 2048).expect("make preview");
        let preview = image::open(&out).expect("open preview").to_rgb8();
        assert_eq!(preview.dimensions(), (2048, 1365));
        let [r, g, b] = preview.get_pixel(1000, 600).0;
        assert!(r > 200 && g < 40 && b < 40, "{r} {g} {b}");
    }

    #[test]
    fn full_size_jpeg_keeps_the_original_resolution() {
        // Larger than the 2048 px viewer preview, so a capped conversion would show here.
        let dir = tempfile::tempdir().expect("temp dir");
        let src = dir.path().join("scan.tiff");
        RgbImage::from_fn(3000, 2000, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 7])
        })
        .save(&src)
        .expect("write tiff");
        let jpeg = full_size_jpeg(&src).expect("convert");
        let decoded = image::load_from_memory(&jpeg).expect("decode jpeg");
        assert_eq!((decoded.width(), decoded.height()), (3000, 2000));
    }

    #[test]
    #[ignore = "real CR3 file check via TP_TEST_CR3"]
    fn real_cr3_decode_respects_orientation() {
        let p = std::env::var("TP_TEST_CR3").expect("set TP_TEST_CR3");
        let path = Path::new(&p);
        let orient = exif_orientation_from_file(path);
        let embedded = raw::extract_embedded_raw_jpeg(path);
        let rgb = decode_image_to_srgb(path).expect("decode cr3");
        eprintln!(
            "REAL CR3: orient={orient:?}, embedded_len={:?}, decoded_dims={:?}",
            embedded.as_ref().map(|b| b.len()),
            rgb.dimensions()
        );
        assert!(
            rgb.height() > rgb.width(),
            "expected portrait dims, got {:?}",
            rgb.dimensions()
        );
    }
}
