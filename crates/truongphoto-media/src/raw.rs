pub(crate) mod canon;

use crate::MediaError;
use image::codecs::jpeg::JpegEncoder;
use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_RAW_SCAN_BYTES: u64 = 64 * 1024 * 1024;

#[repr(C)]
struct LibRawProcessedImage {
    image_type: c_int,
    height: u16,
    width: u16,
    colors: u16,
    bits: u16,
    data_size: c_uint,
    data: [u8; 1],
}

type FnLibrawInit = unsafe extern "C" fn(flags: c_uint) -> *mut c_void;
type FnLibrawOpenFile = unsafe extern "C" fn(lr: *mut c_void, file: *const c_char) -> c_int;
#[cfg(target_os = "windows")]
type FnLibrawOpenWFile = unsafe extern "C" fn(lr: *mut c_void, file: *const u16) -> c_int;
type FnLibrawUnpack = unsafe extern "C" fn(lr: *mut c_void) -> c_int;
type FnLibrawDcrawProcess = unsafe extern "C" fn(lr: *mut c_void) -> c_int;
type FnLibrawMakeMemImage =
    unsafe extern "C" fn(lr: *mut c_void, errc: *mut c_int) -> *mut LibRawProcessedImage;
type FnLibrawClearMem = unsafe extern "C" fn(img: *mut LibRawProcessedImage);
type FnLibrawClose = unsafe extern "C" fn(lr: *mut c_void);

struct LibRawHandle {
    ptr: *mut c_void,
    close_fn: FnLibrawClose,
}

impl Drop for LibRawHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.close_fn)(self.ptr) };
        }
    }
}

struct LibRawMemGuard {
    ptr: *mut LibRawProcessedImage,
    clear_fn: FnLibrawClearMem,
}

impl Drop for LibRawMemGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.clear_fn)(self.ptr) };
        }
    }
}

fn libraw_candidate_paths() -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(custom) = std::env::var("TP_LIBRAW_PATH") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            candidates.push(trimmed.to_string());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for cand in [
                    dir.join("libraw.dylib"),
                    dir.parent()
                        .map(|p| p.join("Resources").join("libraw.dylib"))
                        .unwrap_or_default(),
                ] {
                    if cand.is_file() {
                        candidates.push(cand.to_string_lossy().into_owned());
                    }
                }
            }
        }
        candidates.extend([
            "libraw.dylib".to_string(),
            "/opt/homebrew/lib/libraw.dylib".to_string(),
            "/usr/local/lib/libraw.dylib".to_string(),
        ]);
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for rel in ["libraw.dll", "raw.dll", "resources\\libraw.dll"] {
                    let p = dir.join(rel);
                    if p.is_file() {
                        candidates.push(p.to_string_lossy().into_owned());
                    }
                }
            }
        }
        candidates.extend(["libraw.dll".to_string(), "raw.dll".to_string()]);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        candidates.extend([
            "libraw.so".to_string(),
            "libraw.so.23".to_string(),
            "libraw.so.20".to_string(),
        ]);
    }
    candidates
}

fn load_libraw_library() -> Option<&'static libloading::Library> {
    static LIBRAW: std::sync::OnceLock<Option<libloading::Library>> = std::sync::OnceLock::new();
    LIBRAW
        .get_or_init(|| {
            for candidate in libraw_candidate_paths() {
                if let Ok(lib) = unsafe { libloading::Library::new(&candidate) } {
                    return Some(lib);
                }
            }
            None
        })
        .as_ref()
}

/// Attempts runtime dynamic loading and full demosaic via `libraw` (`libloading`), returning `None` if unavailable.
pub fn try_libraw_demosaic_jpeg(path: &Path) -> Option<Vec<u8>> {
    let lib = load_libraw_library()?;

    unsafe {
        let init: libloading::Symbol<'_, FnLibrawInit> = lib.get(b"libraw_init\0").ok()?;
        let unpack: libloading::Symbol<'_, FnLibrawUnpack> = lib.get(b"libraw_unpack\0").ok()?;
        let process: libloading::Symbol<'_, FnLibrawDcrawProcess> =
            lib.get(b"libraw_dcraw_process\0").ok()?;
        let make_mem: libloading::Symbol<'_, FnLibrawMakeMemImage> =
            lib.get(b"libraw_dcraw_make_mem_image\0").ok()?;
        let clear_mem: libloading::Symbol<'_, FnLibrawClearMem> =
            lib.get(b"libraw_dcraw_clear_mem\0").ok()?;
        let close: libloading::Symbol<'_, FnLibrawClose> = lib.get(b"libraw_close\0").ok()?;

        let raw_ptr = init(0);
        if raw_ptr.is_null() {
            return None;
        }
        let handle = LibRawHandle {
            ptr: raw_ptr,
            close_fn: *close,
        };

        let open_rc = {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::ffi::OsStrExt;
                if let Ok(open_wfile) = lib.get::<FnLibrawOpenWFile>(b"libraw_open_wfile\0") {
                    let wide: Vec<u16> = path
                        .as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .collect();
                    open_wfile(handle.ptr, wide.as_ptr())
                } else {
                    let open_file: libloading::Symbol<'_, FnLibrawOpenFile> =
                        lib.get(b"libraw_open_file\0").ok()?;
                    let c_path = CString::new(path.to_str()?).ok()?;
                    open_file(handle.ptr, c_path.as_ptr())
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let open_file: libloading::Symbol<'_, FnLibrawOpenFile> =
                    lib.get(b"libraw_open_file\0").ok()?;
                let c_path = CString::new(path.to_str()?).ok()?;
                open_file(handle.ptr, c_path.as_ptr())
            }
        };
        if open_rc != 0 {
            return None;
        }
        if unpack(handle.ptr) != 0 {
            return None;
        }
        if process(handle.ptr) != 0 {
            return None;
        }

        let mut errc: c_int = 0;
        let mem_ptr = make_mem(handle.ptr, &mut errc);
        if mem_ptr.is_null() || errc != 0 {
            return None;
        }
        let mem_guard = LibRawMemGuard {
            ptr: mem_ptr,
            clear_fn: *clear_mem,
        };

        let image_type = std::ptr::addr_of!((*mem_guard.ptr).image_type).read();
        let height = std::ptr::addr_of!((*mem_guard.ptr).height).read();
        let width = std::ptr::addr_of!((*mem_guard.ptr).width).read();
        let colors = std::ptr::addr_of!((*mem_guard.ptr).colors).read();
        let bits = std::ptr::addr_of!((*mem_guard.ptr).bits).read();
        let data_len = std::ptr::addr_of!((*mem_guard.ptr).data_size).read() as usize;
        if data_len == 0 {
            return None;
        }
        let data_ptr = std::ptr::addr_of!((*mem_guard.ptr).data).cast::<u8>();
        let pixels = std::slice::from_raw_parts(data_ptr, data_len);

        // LIBRAW_IMAGE_JPEG = 1, LIBRAW_IMAGE_BITMAP = 2
        if image_type == 1 {
            return Some(pixels.to_vec());
        }
        if image_type == 2 && colors == 3 && bits == 8 {
            let expected = (width as usize) * (height as usize) * 3;
            if pixels.len() < expected {
                return None;
            }
            let mut jpeg_out = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_out, 95);
            encoder
                .encode(
                    &pixels[..expected],
                    width as u32,
                    height as u32,
                    image::ExtendedColorType::Rgb8,
                )
                .ok()?;
            return Some(jpeg_out);
        }
    }
    None
}

fn read_u16_endian(bytes: &[u8], offset: usize, little: bool) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(if little {
        u16::from_le_bytes([slice[0], slice[1]])
    } else {
        u16::from_be_bytes([slice[0], slice[1]])
    })
}

fn read_u32_endian(bytes: &[u8], offset: usize, little: bool) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(if little {
        u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
    } else {
        u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
    })
}

/// All byte ranges referenced by the initial TIFF directories. Some files
/// (notably Nikon NRW and Ricoh DNG) place the full-size preview *after* the
/// sensor data. Offsets are relative to the file, not this prefix.
fn tiff_jpeg_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let little = match data.get(..4) {
        Some(b"II*\0") => true,
        Some(b"MM\0*") => false,
        _ => return ranges,
    };
    if let Some(start) = read_u32_endian(data, 4, little) {
        collect_tiff_ifd_jpegs(
            data,
            start as usize,
            little,
            0,
            &mut Vec::new(),
            &mut ranges,
        );
    }
    ranges
}

fn collect_tiff_ifd_jpegs(
    data: &[u8],
    ifd_offset: usize,
    little: bool,
    depth: u8,
    seen: &mut Vec<usize>,
    ranges: &mut Vec<(usize, usize)>,
) {
    if depth > 4 || ifd_offset == 0 || seen.len() >= 32 || seen.contains(&ifd_offset) {
        return;
    }
    seen.push(ifd_offset);
    let Some(count) = read_u16_endian(data, ifd_offset, little) else {
        return;
    };

    let mut jpg_offset: Option<usize> = None;
    let mut jpg_len: Option<usize> = None;
    let mut strip_offset: Option<usize> = None;
    let mut strip_len: Option<usize> = None;

    for idx in 0..count as usize {
        let entry = ifd_offset + 2 + idx * 12;
        if entry + 12 > data.len() {
            break;
        }
        let Some(tag) = read_u16_endian(data, entry, little) else {
            break;
        };
        let Some(field_type) = read_u16_endian(data, entry + 2, little) else {
            break;
        };
        let Some(val_count) = read_u32_endian(data, entry + 4, little) else {
            break;
        };
        let Some(val_or_off) = read_u32_endian(data, entry + 8, little) else {
            break;
        };

        match tag {
            0x0201 => jpg_offset = Some(val_or_off as usize),
            0x0202 => jpg_len = Some(val_or_off as usize),
            0x0111 if val_count == 1 => strip_offset = Some(val_or_off as usize),
            0x0117 if val_count == 1 => strip_len = Some(val_or_off as usize),
            // SubIFDs (0x014A) or ExifIFD (0x8769)
            0x014A | 0x8769 => {
                if val_count == 1 {
                    collect_tiff_ifd_jpegs(
                        data,
                        val_or_off as usize,
                        little,
                        depth + 1,
                        seen,
                        ranges,
                    );
                } else if matches!(field_type, 4 | 13) && val_count <= 16 {
                    let table_off = val_or_off as usize;
                    for i in 0..val_count as usize {
                        if let Some(sub_off) = read_u32_endian(data, table_off + i * 4, little) {
                            collect_tiff_ifd_jpegs(
                                data,
                                sub_off as usize,
                                little,
                                depth + 1,
                                seen,
                                ranges,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    for (off_opt, len_opt) in [(jpg_offset, jpg_len), (strip_offset, strip_len)] {
        if let (Some(off), Some(len)) = (off_opt, len_opt) {
            if len >= 128 && (len as u64) <= MAX_RAW_SCAN_BYTES && !ranges.contains(&(off, len)) {
                ranges.push((off, len));
            }
        }
    }

    // Follow NextIFD pointer
    let next_ptr_off = ifd_offset + 2 + (count as usize) * 12;
    if let Some(next_off) = read_u32_endian(data, next_ptr_off, little) {
        if next_off != 0 && (next_off as usize) != ifd_offset {
            collect_tiff_ifd_jpegs(data, next_off as usize, little, depth + 1, seen, ranges);
        }
    }
}

/// Returns `(width, height)` from the frame header when a JPEG stream uses a DCT frame (baseline
/// `SOF0`, extended `SOF1`, or progressive `SOF2`) that standard decoders support.
///
/// Only the header is inspected, so this also works for streams truncated by a partial read.
/// Canon CR2 (and other TIFF-based RAWs) store the sensor data itself as a lossless JPEG
/// (`SOF3`) strip, which is usually the largest `FF D8 FF` stream in the file; picking it as the
/// "preview" makes decoding fail and skips the real full-size preview in IFD0.
fn dct_jpeg_header(stream: &[u8]) -> Option<((u32, u32), u8)> {
    if stream.len() < 4 || stream[0] != 0xFF || stream[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < stream.len() {
        if stream[i] != 0xFF {
            return None;
        }
        let marker = stream[i + 1];
        match marker {
            0xFF => {
                i += 1;
                continue;
            }
            0xC0..=0xC2 => {
                let h = u16::from_be_bytes([*stream.get(i + 5)?, *stream.get(i + 6)?]);
                let w = u16::from_be_bytes([*stream.get(i + 7)?, *stream.get(i + 8)?]);
                return (w > 0 && h > 0)
                    .then_some(((u32::from(w), u32::from(h)), *stream.get(i + 9)?));
            }
            // SOF3 (lossless), SOF5..SOF15 (hierarchical / arithmetic): not supported.
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return None,
            0xD8 | 0x01 | 0xD0..=0xD7 => {
                i += 2;
                continue;
            }
            0xDA | 0xD9 => return None,
            _ => {
                let seg_len = u16::from_be_bytes([stream[i + 2], stream[i + 3]]) as usize;
                if seg_len < 2 {
                    return None;
                }
                i += 2 + seg_len;
            }
        }
    }
    None
}

fn dct_jpeg_dims(stream: &[u8]) -> Option<(u32, u32)> {
    dct_jpeg_header(stream).map(|(dims, _)| dims)
}

fn is_dct_jpeg(stream: &[u8]) -> bool {
    dct_jpeg_dims(stream).is_some()
}

#[derive(Clone, Copy)]
struct IndexedPreview {
    offset: usize,
    len: usize,
    dims: (u32, u32),
}

impl IndexedPreview {
    fn read(self, file: &mut File, prefix: &[u8]) -> Option<Vec<u8>> {
        let existing = prefix.get(self.offset..).unwrap_or_default();
        let copied = existing.len().min(self.len);
        let mut jpeg = vec![0; self.len];
        jpeg[..copied].copy_from_slice(&existing[..copied]);
        if copied < self.len {
            file.seek(SeekFrom::Start((self.offset + copied) as u64))
                .ok()?;
            file.read_exact(&mut jpeg[copied..]).ok()?;
        }
        let end = find_jpeg_end_offset(&jpeg, 0)?;
        jpeg.truncate(end);
        Some(jpeg)
    }
}

/// Probe only JPEG headers, reusing the prefix wherever possible. Reject
/// sensor strips (including lossless SOF3), auxiliary masks and short reads.
fn indexed_previews(file: &mut File, file_len: u64, prefix: &[u8]) -> Vec<IndexedPreview> {
    let mut result = Vec::new();
    let mut scratch = Vec::new();
    for (offset, len) in tiff_jpeg_ranges(prefix) {
        if offset as u64 + len as u64 > file_len {
            continue;
        }
        let header_len = len.min(64 << 10);
        let header = match prefix.get(offset..offset + header_len) {
            Some(bytes) => bytes,
            None => {
                scratch.resize(header_len, 0);
                if file.seek(SeekFrom::Start(offset as u64)).is_err()
                    || file.read_exact(&mut scratch).is_err()
                {
                    continue;
                }
                &scratch
            }
        };
        if let Some((dims, 3)) = dct_jpeg_header(header) {
            result.push(IndexedPreview { offset, len, dims });
        }
    }
    result.sort_unstable_by_key(|p| p.dims.0 * p.dims.1);
    result
}

/// Embedded RAW preview picked for a target size, plus the dimensions of the largest preview in
/// the file header (close to the sensor's output size, useful when EXIF lacks dimensions).
#[derive(Debug, Clone)]
pub struct SizedRawPreview {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub largest_dims: (u32, u32),
}

/// Picks the smallest complete DCT JPEG whose long edge is at least `min_long_edge` from `data`.
fn pick_sized_preview(data: &[u8], min_long_edge: u32) -> Option<SizedRawPreview> {
    let mut best: Option<(&[u8], (u32, u32))> = None;
    let mut largest: Option<(u32, u32)> = None;
    let mut pos = 0usize;
    while pos + 4 < data.len() {
        let Some(rel) = data[pos..].windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) else {
            break;
        };
        let start = pos + rel;
        pos = start + 3;
        // Apple ProRAW also embeds smaller one-channel auxiliary images.
        // Choosing one for the grid or face detector can replace the photo
        // with a mask. A true monochrome file can still use the full decoder.
        let Some((dims, 3)) = dct_jpeg_header(&data[start..]) else {
            continue;
        };
        if largest.is_none_or(|(w, h)| dims.0 * dims.1 > w * h) {
            largest = Some(dims);
        }
        if dims.0.max(dims.1) < min_long_edge {
            continue;
        }
        // Only complete streams: a head-only read may cut the full-size preview short.
        let Some(end) = find_jpeg_end_offset(data, start) else {
            continue;
        };
        if best.is_none_or(|(_, (bw, bh))| dims.0 * dims.1 < bw * bh) {
            best = Some((&data[start..end], dims));
        }
        pos = end;
    }
    let (jpeg, (width, height)) = best?;
    Some(SizedRawPreview {
        jpeg: jpeg.to_vec(),
        width,
        height,
        largest_dims: largest.unwrap_or((width, height)),
    })
}

/// Prefer a small preview near the start of the file. Read a distant
/// full-size JPEG only when the requested edge requires it. Its header
/// alone can supply missing photo dimensions for the grid.
pub fn extract_raw_preview_for_size(path: &Path, min_long_edge: u32) -> Option<SizedRawPreview> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut buf = vec![0; file_len.min(2 << 20) as usize];
    file.read_exact(&mut buf).ok()?;
    let found = pick_sized_preview(&buf, min_long_edge);
    if found
        .as_ref()
        .is_some_and(|p| p.largest_dims.0.max(p.largest_dims.1) >= 2048)
    {
        return found;
    }
    let indexed = indexed_previews(&mut file, file_len, &buf);
    let largest = indexed.last().map(|p| p.dims);
    if let Some(mut preview) = found {
        if let Some((w, h)) = largest {
            let (pw, ph) = preview.largest_dims;
            if w * h > pw * ph {
                preview.largest_dims = (w, h);
            }
        }
        return Some(preview);
    }
    if let Some(p) = indexed
        .iter()
        .find(|p| p.dims.0.max(p.dims.1) >= min_long_edge)
    {
        if let Some(jpeg) = p.read(&mut file, &buf) {
            return Some(SizedRawPreview {
                jpeg,
                width: p.dims.0,
                height: p.dims.1,
                largest_dims: largest.unwrap_or(p.dims),
            });
        }
    }
    let have = buf.len();
    if file_len <= have as u64 {
        return None;
    }
    file.seek(SeekFrom::Start(have as u64)).ok()?;
    buf.resize(file_len.min(8 << 20) as usize, 0);
    file.read_exact(&mut buf[have..]).ok()?;
    pick_sized_preview(&buf, min_long_edge)
}

/// Walks a JPEG bitstream starting at `start` (`FF D8 FF`) by skipping segment lengths
/// (so embedded EXIF APP1 thumbnails' `FF D9` markers do not prematurely truncate the stream)
/// and scanning entropy-coded data after `FF DA` (SOS) until the true `FF D9` (EOI).
fn find_jpeg_end_offset(data: &[u8], start: usize) -> Option<usize> {
    if start + 4 > data.len() || data[start] != 0xFF || data[start + 1] != 0xD8 {
        return None;
    }
    let mut i = start + 2;
    while i + 1 < data.len() {
        // Advance to next marker prefix 0xFF (skip padding 0xFF bytes).
        if data[i] != 0xFF {
            return None;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            return None;
        }
        let marker = data[i];
        i += 1;
        match marker {
            0xD9 => return Some(i),         // EOI
            0x01 | 0xD0..=0xD8 => continue, // Standalone markers (TEM, RST0..7, SOI)
            0xDA => {
                // SOS header length + entropy-coded scan until unstuffed non-RST marker.
                if i + 2 > data.len() {
                    return None;
                }
                let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > data.len() {
                    return None;
                }
                i += seg_len;
                while i + 1 < data.len() {
                    if data[i] == 0xFF {
                        let next = data[i + 1];
                        if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                            i += 2;
                            continue;
                        }
                        if next == 0xFF {
                            i += 1;
                            continue;
                        }
                        if next == 0xD9 {
                            return Some(i + 2);
                        }
                        // Another marker (e.g., progressive JPEG DHT/SOS/DRI): resume outer marker loop.
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                if i + 2 > data.len() {
                    return None;
                }
                let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
                if seg_len < 2 || i + seg_len > data.len() {
                    return None;
                }
                i += seg_len;
            }
        }
    }
    None
}

fn scan_largest_jpeg_stream(data: &[u8]) -> Option<&[u8]> {
    let mut best: Option<&[u8]> = None;
    let mut pos = 0usize;
    while pos + 4 < data.len() {
        let Some(rel_start) = data[pos..].windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) else {
            break;
        };
        let start = pos + rel_start;
        if let Some(end) = find_jpeg_end_offset(data, start) {
            let candidate = &data[start..end];
            if is_dct_jpeg(candidate) && best.is_none_or(|cur| candidate.len() > cur.len()) {
                best = Some(candidate);
            }
            pos = end;
        } else if let Some(end_rel) = data[start + 3..].windows(2).position(|w| w == [0xFF, 0xD9]) {
            let end = start + 3 + end_rel + 2;
            let candidate = &data[start..end];
            if is_dct_jpeg(candidate) && best.is_none_or(|cur| candidate.len() > cur.len()) {
                best = Some(candidate);
            }
            pos = end;
        } else {
            pos = start + 3;
        }
    }
    best
}

/// Extracts the largest embedded JPEG preview from RAW bytes (TIFF IFD `JpgFromRaw`/`PreviewImage` or embedded stream).
pub fn extract_embedded_raw_jpeg_bytes(data: &[u8]) -> Option<Vec<u8>> {
    let best = tiff_jpeg_ranges(data)
        .into_iter()
        .filter_map(|(off, len)| data.get(off..off.checked_add(len)?))
        .filter_map(|bytes| {
            let ((w, h), channels) = dct_jpeg_header(bytes)?;
            Some(((channels == 3, w * h, bytes.len()), bytes))
        })
        .max_by_key(|(key, _)| *key)
        .map(|(_, data)| data);

    if let Some(found) = best {
        if found.len() >= 1024 {
            return Some(found.to_vec());
        }
    }

    if let Some(stream) = scan_largest_jpeg_stream(data) {
        if best.is_none_or(|b| stream.len() > b.len()) {
            return Some(stream.to_vec());
        }
    }

    best.map(|b| b.to_vec())
}

/// Extracts the largest embedded JPEG preview from a RAW file on disk.
pub fn extract_embedded_raw_jpeg(path: &Path) -> Option<Vec<u8>> {
    // Canon's first display sample has an explicit byte range. Avoid
    // reading the sensor tracks to return the same embedded JPEG.
    if let Some(jpeg) = canon::primary_jpeg(path) {
        return Some(jpeg);
    }
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut buf = vec![0; file_len.min(512 << 10) as usize];
    file.read_exact(&mut buf).ok()?;
    if let Some(preview) = indexed_previews(&mut file, file_len, &buf).last() {
        // An EXIF thumbnail alone is not proof that the full image is absent.
        if preview.dims.0.max(preview.dims.1) >= 640 {
            if let Some(jpeg) = preview.read(&mut file, &buf) {
                return Some(jpeg);
            }
        }
    }
    let have = buf.len();
    if file_len > have as u64 {
        file.seek(SeekFrom::Start(have as u64)).ok()?;
        buf.resize(file_len.min(MAX_RAW_SCAN_BYTES) as usize, 0);
        file.read_exact(&mut buf[have..]).ok()?;
    }
    extract_embedded_raw_jpeg_bytes(&buf)
}

#[cfg(target_os = "macos")]
pub(crate) fn sips_convert_to_jpeg(path: &Path, quality: u8) -> Result<Vec<u8>, MediaError> {
    sips_convert_to_jpeg_max_edge(path, quality, None)
}

/// Like [`sips_convert_to_jpeg`], shrinking the image so its long edge is at most `max_edge`.
#[cfg(target_os = "macos")]
pub(crate) fn sips_convert_to_jpeg_max_edge(
    path: &Path,
    quality: u8,
    max_edge: Option<u32>,
) -> Result<Vec<u8>, MediaError> {
    let resize: Vec<String> = max_edge
        .map(|edge| vec!["-Z".to_string(), edge.to_string()])
        .unwrap_or_default();
    let tmp = tempfile::Builder::new()
        .prefix("tp_sips_")
        .suffix(".jpg")
        .tempfile()?;
    let out_path = tmp.path();

    let srgb_icc = Path::new("/System/Library/ColorSync/Profiles/sRGB Profile.icc");
    let q_str = quality.to_string();

    let mut cmd = std::process::Command::new("/usr/bin/sips");
    if srgb_icc.exists() {
        cmd.args([
            "-s",
            "format",
            "jpeg",
            "-s",
            "formatOptions",
            &q_str,
            "--matchTo",
            "/System/Library/ColorSync/Profiles/sRGB Profile.icc",
        ]);
    } else {
        cmd.args(["-s", "format", "jpeg", "-s", "formatOptions", &q_str]);
    }
    cmd.args(&resize).arg(path).arg("--out").arg(out_path);
    let status = truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(30),
    );

    let output = match status {
        Ok(out) if out.status.success() => out,
        Ok(out) => {
            // Retry without --matchTo in case sips rejects profile matching on some inputs
            let mut retry_cmd = std::process::Command::new("/usr/bin/sips");
            retry_cmd
                .args(["-s", "format", "jpeg", "-s", "formatOptions", &q_str])
                .args(&resize)
                .arg(path)
                .arg("--out")
                .arg(out_path);
            let retry = truongphoto_core::process::run_command_with_timeout(
                &mut retry_cmd,
                std::time::Duration::from_secs(30),
            )?;
            if !retry.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(MediaError::ExternalTool {
                    tool: "sips",
                    message: stderr,
                });
            }
            retry
        }
        Err(e) => {
            return Err(MediaError::ExternalTool {
                tool: "sips",
                message: e.to_string(),
            });
        }
    };
    let _ = output;
    let bytes = std::fs::read(out_path)?;
    if bytes.is_empty() {
        return Err(MediaError::Decode("sips produced empty JPEG".to_string()));
    }
    Ok(bytes)
}

#[cfg(any(target_os = "macos", test))]
fn needs_native_render(camera: Option<&(image::RgbImage, (u32, u32))>) -> bool {
    camera.is_none_or(|(image, full)| image.dimensions() != *full)
}

/// Demosaics/converts a camera RAW file to JPEG Q95, reporting the decoder backend used (`libraw` | `imageio` | `embedded_preview`).
pub fn demosaic_raw_to_jpeg(path: &Path) -> Result<(Vec<u8>, &'static str), MediaError> {
    if let Some(bytes) = try_libraw_demosaic_jpeg(path) {
        return Ok((bytes, "libraw"));
    }

    // A Canon HDR file can carry a full-resolution tiled HEVC still in
    // addition to its small gallery preview. Use the same PQ conversion for
    // both views, keeping ImageIO for small previews and other RAW formats.
    let camera = canon::hdr(path, 0);
    #[cfg(target_os = "macos")]
    if needs_native_render(camera.as_ref()) {
        if let Ok(bytes) = sips_convert_to_jpeg(path, 95) {
            return Ok((bytes, "imageio"));
        }
    }

    if let Some((rgb, _)) = camera {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| MediaError::Decode(format!("Could not encode Canon preview: {e}")))?;
        return Ok((jpeg, "embedded_preview"));
    }

    if let Some(bytes) = extract_embedded_raw_jpeg(path) {
        let outer_orient = crate::decode::exif_orientation_from_file(path);
        if outer_orient.is_some_and(|o| o != image::metadata::Orientation::NoTransforms) {
            if let Ok(rgb) =
                crate::decode::decode_jpeg_bytes_with_exif_and_icc(&bytes, outer_orient)
            {
                let mut oriented_jpeg = Vec::new();
                let mut enc = JpegEncoder::new_with_quality(&mut oriented_jpeg, 95);
                if enc
                    .encode(
                        rgb.as_raw(),
                        rgb.width(),
                        rgb.height(),
                        image::ExtendedColorType::Rgb8,
                    )
                    .is_ok()
                {
                    return Ok((oriented_jpeg, "embedded_preview"));
                }
            }
        }
        return Ok((bytes, "embedded_preview"));
    }

    Err(MediaError::Decode(format!(
        "unable to demosaic or extract preview from RAW file {}",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_full_size_camera_render_can_skip_the_native_decoder() {
        assert!(needs_native_render(None));
        let mut still = (image::RgbImage::new(12, 18), (120, 180));
        assert!(needs_native_render(Some(&still)));
        still.1 = (18, 12);
        assert!(needs_native_render(Some(&still)));
        still.1 = (12, 18);
        assert!(!needs_native_render(Some(&still)));
    }

    /// Fake JPEG stream with a JFIF APP0 segment, a start-of-frame marker `sof`, filler data and EOI.
    fn fake_jpeg_with_sof(sof: u8, filler_len: usize) -> Vec<u8> {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend_from_slice(&[b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]);
        jpeg.extend_from_slice(&[0xFF, sof, 0x00, 0x11]);
        jpeg.extend_from_slice(&[0x08, 0x00, 0x10, 0x00, 0x10, 0x03]);
        jpeg.extend_from_slice(&[0x01, 0x11, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00]);
        jpeg.extend_from_slice(&vec![0xAB; filler_len]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    /// Little-endian TIFF entry (`LONG`, count 1).
    fn tiff_long_entry(out: &mut Vec<u8>, tag: u16, value: u32) {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn distant_preview_supplies_dimensions_without_replacing_a_small_grid_jpeg() {
        use std::io::Write;
        let encode = |w: u32, h: u32| {
            let mut data = Vec::new();
            JpegEncoder::new(&mut data)
                .encode(
                    &vec![127; (w * h * 3) as usize],
                    w,
                    h,
                    image::ExtendedColorType::Rgb8,
                )
                .unwrap();
            data
        };
        let small = encode(320, 240);
        let large = encode(800, 600);
        let offset = 9 << 20;
        let mut header = b"II*\0\x08\0\0\0".to_vec();
        header.extend(2u16.to_le_bytes());
        tiff_long_entry(&mut header, 0x0201, 68);
        tiff_long_entry(&mut header, 0x0202, small.len() as u32);
        header.extend(38u32.to_le_bytes());
        header.extend(2u16.to_le_bytes());
        tiff_long_entry(&mut header, 0x0111, offset);
        tiff_long_entry(&mut header, 0x0117, large.len() as u32);
        // A repeated directory must not duplicate either range.
        header.extend(8u32.to_le_bytes());
        assert_eq!(tiff_jpeg_ranges(&header).len(), 2);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&header).unwrap();
        file.write_all(&small).unwrap();
        let embedded = extract_raw_preview_for_size(file.path(), 300).unwrap();
        assert_eq!(embedded.largest_dims, (320, 240));
        file.seek(SeekFrom::Start(u64::from(offset))).unwrap();
        file.write_all(&large).unwrap();
        let thumbnail = extract_raw_preview_for_size(file.path(), 300).unwrap();
        assert_eq!(thumbnail.jpeg, small);
        assert_eq!(thumbnail.largest_dims, (800, 600));
        let web = extract_raw_preview_for_size(file.path(), 600).unwrap();
        assert_eq!(web.jpeg, large);
        assert_eq!(extract_embedded_raw_jpeg(file.path()).unwrap(), large);
    }

    #[test]
    fn smaller_grayscale_planes_cannot_replace_the_colour_photo() {
        use image::{codecs::jpeg::JpegEncoder, ExtendedColorType};
        let mut raw = b"camera".to_vec();
        let mut jpeg = vec![];
        JpegEncoder::new(&mut jpeg)
            .encode(&[33; 96 * 64 * 3], 96, 64, ExtendedColorType::Rgb8)
            .unwrap();
        raw.extend_from_slice(&jpeg);
        let mut mask = vec![];
        JpegEncoder::new(&mut mask)
            .encode(&[22; 48 * 32], 48, 32, ExtendedColorType::L8)
            .unwrap();
        raw.extend_from_slice(&mask);
        assert_eq!(pick_sized_preview(&raw, 32).unwrap().jpeg, jpeg);
        assert!(pick_sized_preview(&mask, 32).is_none());
        assert_eq!(extract_embedded_raw_jpeg_bytes(&mask), Some(mask));
    }

    #[test]
    fn rw2_sensor_borders_take_precedence_over_an_embedded_preview() {
        let dir = tempfile::tempdir().unwrap();
        for (extension, orientation, top, left, bottom, right, expected) in [
            ("RW2", 1, 12, 40, 3900, 5224, (5184, 3888)),
            ("rw2", 6, 12, 40, 3900, 5224, (3888, 5184)),
            ("rw2", 1, 12, 40, 3900, 6000, (1920, 1440)),
            ("rw2", 1, 12, 40, 3900, 30, (1920, 1440)),
            ("rw2", 1, 12, 40, 12, 5224, (1920, 1440)),
            ("rw2", 1, 12, 40, 4010, 5224, (1920, 1440)),
            ("ORF", 1, 12, 40, 3900, 5224, (1920, 1440)),
        ] {
            let file = dir.path().join(format!("camera.{extension}"));
            let mut data = if extension == "ORF" {
                b"IIRO"
            } else {
                b"IIU\0"
            }
            .to_vec();
            data.extend(8u32.to_le_bytes());
            data.extend(9u16.to_le_bytes());
            for (tag, value) in [
                (2u16, 5280u16),
                (3, 4000),
                (4, top),
                (5, left),
                (6, bottom),
                (7, right),
                (0x100, 1920),
                (0x101, 1440),
                (0x112, orientation),
            ] {
                data.extend(tag.to_le_bytes());
                data.extend(3u16.to_le_bytes());
                data.extend(1u32.to_le_bytes());
                data.extend(u32::from(value).to_le_bytes());
            }
            data.extend(0u32.to_le_bytes());
            std::fs::write(&file, &data).unwrap();
            let meta = crate::metadata::extract_metadata(&file).unwrap();
            assert_eq!(
                meta.width.zip(meta.height),
                Some(expected),
                "{extension} {orientation} {bottom} {right}"
            );
            assert_eq!(std::fs::read(&file).unwrap(), data);
        }
    }

    #[test]
    fn raw_tiff_tags_outside_the_first_block_are_available_without_changing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        for (ext, identifier) in [("CR2", b"II*\0"), ("ORF", b"IIRO"), ("RW2", b"IIU\0")] {
            let file = dir.path().join(format!("camera.{ext}"));
            let mut data = identifier.to_vec();
            data.extend(8u32.to_le_bytes());
            data.extend(4u16.to_le_bytes());
            tiff_long_entry(&mut data, 0x0100, 160);
            tiff_long_entry(&mut data, 0x0101, 120);
            // Model, stored beyond the first 256 KiB.
            data.extend(0x0110u16.to_le_bytes());
            data.extend(2u16.to_le_bytes());
            data.extend(7u32.to_le_bytes());
            data.extend(300_000u32.to_le_bytes());
            data.extend(0x0112u16.to_le_bytes());
            data.extend(3u16.to_le_bytes());
            data.extend(1u32.to_le_bytes());
            data.extend(6u32.to_le_bytes());
            data.extend(0u32.to_le_bytes());
            data.resize(300_000, 0);
            data.extend(b"Sample\0");
            std::fs::write(&file, &data).unwrap();
            let info = crate::metadata::extract_metadata(&file).unwrap();
            let photo = info.photo_meta.unwrap();
            assert_eq!(photo.camera_model.as_deref(), Some("Sample"));
            assert_eq!(photo.orientation, Some(6));
            assert_eq!(
                info.width, None,
                "IFD0 thumbnail width must not supersede the photo"
            );
            assert_eq!(
                crate::decode::exif_orientation_from_file(&file),
                Some(image::metadata::Orientation::Rotate90)
            );
            assert_eq!(std::fs::read(&file).unwrap(), data);
        }
    }

    #[test]
    fn cr2_style_lossless_raw_strip_is_skipped_for_ifd0_preview() {
        // CR2 layout: IFD0 strip = full-size baseline JPEG preview; IFD3 strip = lossless (SOF3)
        // sensor data that is much larger and must never be chosen as the preview.
        let preview = fake_jpeg_with_sof(0xC0, 4096);
        let lossless = fake_jpeg_with_sof(0xC3, 64 * 1024);

        // Header (8) + IFD0 (2 + 2*12 + 4 = 30) + IFD1 (30) = 68 bytes before payloads.
        let preview_off = 68u32;
        let lossless_off = preview_off + preview.len() as u32;
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff_long_entry(&mut tiff, 0x0111, preview_off);
        tiff_long_entry(&mut tiff, 0x0117, preview.len() as u32);
        tiff.extend_from_slice(&38u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff_long_entry(&mut tiff, 0x0111, lossless_off);
        tiff_long_entry(&mut tiff, 0x0117, lossless.len() as u32);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), preview_off as usize);
        tiff.extend_from_slice(&preview);
        tiff.extend_from_slice(&lossless);

        let extracted = extract_embedded_raw_jpeg_bytes(&tiff).expect("should extract preview");
        assert_eq!(extracted, preview);
        assert!(!is_dct_jpeg(&lossless));
        assert!(is_dct_jpeg(&fake_jpeg_with_sof(0xC2, 16)));
    }

    #[test]
    fn extracts_embedded_tiff_ifd_jpeg_from_synthetic_raw() {
        let fake_jpeg = fake_jpeg_with_sof(0xC0, 2048);

        // Minimal little-endian TIFF with IFD0 containing JpgFromRaw offset (0x0201) + length (0x0202)
        // Header: 8 bytes ("II*\0" + IFD0 offset 8)
        // IFD0: 2 (count=2) + 2*12 (entries) + 4 (next_ifd=0) = 30 bytes -> JPEG starts at 38
        let jpeg_offset = 38u32;
        let jpeg_len = fake_jpeg.len() as u32;

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());

        // Tag 0x0201 (LONG=4, count=1, value=jpeg_offset)
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&jpeg_offset.to_le_bytes());

        // Tag 0x0202 (LONG=4, count=1, value=jpeg_len)
        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&jpeg_len.to_le_bytes());

        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), jpeg_offset as usize);
        tiff.extend_from_slice(&fake_jpeg);

        let extracted = extract_embedded_raw_jpeg_bytes(&tiff).expect("should extract preview");
        assert_eq!(extracted, fake_jpeg);
    }

    #[test]
    fn missing_libraw_returns_none_cleanly() {
        let res = try_libraw_demosaic_jpeg(Path::new("/nonexistent/sample.cr3"));
        assert!(res.is_none());
    }
}
