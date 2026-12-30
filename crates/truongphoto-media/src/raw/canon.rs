//! Canon CR3 stores the rendered still in the first CRAW track. In HDR PQ mode
//! both that image and the small PRVW are HEVC, not JPEG. The sensor tracks
//! are separate. Only a single still with explicit sample bounds is used here.
//! Layout reference: https://github.com/lclevy/canon_cr3#hdr

use crate::video;
use image::{DynamicImage, RgbImage};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

type Size = (u32, u32);
const HEADER_LIMIT: usize = 8 << 20;
const SAMPLE_LIMIT: usize = 64 << 20;
const MAX_PIXELS: u64 = 64_000_000;

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn size(data: &[u8], at: usize) -> Option<Size> {
    let w = u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?);
    let h = u16::from_be_bytes(data.get(at + 2..at + 4)?.try_into().ok()?);
    (w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_PIXELS)
        .then_some((u32::from(w), u32::from(h)))
}

/// The metadata we support consists of ordinary (32-bit length) ISO boxes.
/// Skip unfamiliar siblings, never search the actual sensor data for tags.
fn child<'a>(mut data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    while !data.is_empty() {
        let n = be32(data, 0)? as usize;
        let payload = data.get(8..n)?;
        if data.get(4..8)? == name {
            return Some(payload);
        }
        data = data.get(n..)?;
    }
    None
}

fn read_segment(file: &mut File, offset: u64, size: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut data = vec![0; size];
    file.read_exact(&mut data).ok()?;
    Some(data)
}

struct Track {
    file: File,
    header_end: u64,
    start: u64,
    len: usize,
    full: Size,
    // HEVC configuration for the tiled display image, absent on JPEG cameras.
    hevc: Option<Vec<u8>>,
}

impl Track {
    fn open(path: &Path) -> Option<Self> {
        if !path.extension()?.to_str()?.eq_ignore_ascii_case("cr3") {
            return None;
        }
        let mut file = File::open(path).ok()?;
        let mut header = [0; 12];
        file.read_exact(&mut header).ok()?;
        if &header[4..] != b"ftypcrx " {
            return None;
        }
        let offset = u64::from(be32(&header, 0)?);
        if !(12..=4096).contains(&offset) {
            return None;
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut header[..8]).ok()?;
        let len = be32(&header, 0)? as usize;
        if &header[4..8] != b"moov" || !(8..=HEADER_LIMIT).contains(&len) {
            return None;
        }
        let moov = read_segment(&mut file, offset + 8, len - 8)?;
        let mut table = moov.as_slice();
        for name in [b"trak", b"mdia", b"minf", b"stbl"] {
            table = child(table, name)?;
        }
        let desc = child(table, b"stsd")?;
        let entry = child(desc.get(8..)?, b"CRAW")?;
        let full = size(entry, 24)?;
        let codec = entry.get(82..)?;
        let hevc = if let Some(fields) = child(codec, b"HEVC") {
            Some(fields.get(4..)?.to_vec())
        } else {
            child(codec, b"JPEG")?;
            None
        };
        let sizes = child(table, b"stsz")?;
        let offsets = child(table, b"co64")?;
        if be32(sizes, 8)? != 1 || be32(offsets, 4)? != 1 {
            return None;
        }
        let mut length = be32(sizes, 4)? as usize;
        if length == 0 {
            length = be32(sizes, 12)? as usize;
        }
        let start = u64::from_be_bytes(offsets.get(8..16)?.try_into().ok()?);
        let header_end = offset + len as u64;
        if !(4..=SAMPLE_LIMIT).contains(&length)
            || start < header_end
            || start.checked_add(length as u64)? > file.metadata().ok()?.len()
        {
            return None;
        }
        Some(Self {
            file,
            header_end,
            start,
            len: length,
            full,
            hevc,
        })
    }

    /// Fetch only the camera preview on the gallery and analysis paths.
    fn small_hdr(&mut self) -> Option<RgbImage> {
        let len = usize::try_from(self.start - self.header_end).ok()?;
        if len > HEADER_LIMIT {
            return None;
        }
        let data = read_segment(&mut self.file, self.header_end, len)?;
        let pos = data.windows(4).position(|s| s == b"PRVW")?.checked_sub(4)?;
        let preview = child(data.get(pos..)?, b"PRVW")?;
        if preview.first() != Some(&1) || preview.get(4..6)? != [0, 2] {
            return None;
        }
        let dims = size(preview, 6)?;
        let fields = preview.get(16..16 + be32(preview, 12)? as usize)?;
        let data = child(fields, b"IMGD")?;
        render(fields, data, dims, (1, 1))
    }

    fn large_hdr(&mut self) -> Option<RgbImage> {
        let fields = self.hevc.as_deref()?;
        let grid = child(fields, b"GRID")?;
        let cols = u32::from(*grid.get(11)?) + 1;
        let rows = u32::from(*grid.get(10)?) + 1;
        if cols * rows != be32(grid, 4)? || cols * rows > 64 || size(grid, 12)? != self.full {
            return None;
        }
        let data = read_segment(&mut self.file, self.start, self.len)?;
        render(fields, &data, self.full, (cols, rows))
    }
}

pub(super) fn primary_jpeg(path: &Path) -> Option<Vec<u8>> {
    let mut t = Track::open(path)?;
    if t.hevc.is_some() {
        return None;
    }
    let bytes = read_segment(&mut t.file, t.start, t.len)?;
    (super::dct_jpeg_dims(&bytes) == Some(t.full)).then_some(bytes)
}

pub(crate) fn hdr(path: &Path, max_edge: u32) -> Option<(RgbImage, Size)> {
    let mut track = Track::open(path)?;
    track.hevc.as_ref()?;
    let rgb = if (1..=2048).contains(&max_edge) {
        track.small_hdr().or_else(|| track.large_hdr())?
    } else {
        track.large_hdr().or_else(|| track.small_hdr())?
    };
    let dims = rgb.dimensions();
    let mut output = DynamicImage::ImageRgb8(rgb);
    if let Some(orientation) = crate::decode::exif_orientation_from_file(path) {
        output.apply_orientation(orientation);
    }
    let mut full = track.full;
    if output.width() != dims.0 {
        full = (full.1, full.0);
    }
    Some((output.into_rgb8(), full))
}

/// Convert parameter sets and length-prefixed slices to the Annex B stream
/// consumed by FFmpeg. Each Canon tile contains one or more slices of one still.
fn write_annex_b(mut out: impl Write, config: &[u8], mut sample: &[u8], tiles: u32) -> Option<()> {
    if *config.first()? != 1 || *config.get(21)? & 3 != 3 {
        return None;
    }
    let mut params = config.get(23..)?;
    let mut required = 0u8;
    let mut emit = |bytes: &[u8]| {
        out.write_all(&[0, 0, 0, 1]).ok()?;
        out.write_all(bytes).ok()
    };
    for _ in 0..*config.get(22)? {
        let kind = *params.first()? & 0x3f;
        let count = u16::from_be_bytes(params.get(1..3)?.try_into().ok()?);
        params = params.get(3..)?;
        for _ in 0..count {
            let n = u16::from_be_bytes(params.get(..2)?.try_into().ok()?) as usize;
            let nal = params.get(2..2 + n)?;
            if n < 2 || (nal[0] >> 1) & 63 != kind {
                return None;
            }
            if (32..=34).contains(&kind) {
                required |= 1 << (kind - 32);
                emit(nal)?;
            }
            params = params.get(2 + n..)?;
        }
    }
    if required != 7 {
        return None;
    }
    for _ in 0..tiles {
        let n = be32(sample, 0)? as usize;
        let mut tile = sample.get(4..4 + n)?;
        sample = sample.get(4 + n..)?;
        let mut first = true;
        while !tile.is_empty() {
            let len = be32(tile, 0)? as usize;
            let nal = tile.get(4..4 + len)?;
            // An IDR picture, with the first-slice bit set only once per tile.
            if len < 3 || !matches!((nal[0] >> 1) & 63, 19 | 20) || (nal[2] & 0x80 != 0) != first {
                return None;
            }
            emit(nal)?;
            tile = tile.get(4 + len..)?;
            first = false;
        }
        if first {
            return None;
        }
    }
    out.flush().ok()
}

// Tone-map each tile before assembly. A full 45 MP float RGB intermediate
// alone would need over half a gigabyte. Use the same peak across tiles.
const PQ_TO_SRGB:&str="zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=mobius:desat=1:peak=10,zscale=t=iec61966-2-1:r=full,format=gbrp,format=rgb24";

fn render(fields: &[u8], data: &[u8], (w, h): Size, (cols, rows): Size) -> Option<RgbImage> {
    let colour = child(fields, b"colr")?;
    if !colour.starts_with(b"nclx\x00\x09\x00\x10\x00\x09") {
        return None;
    }
    let sz = child(fields, b"CISZ")?;
    let (tw, th) = (be32(sz, 4)?, be32(sz, 8)?);
    if !(1..=8192).contains(&tw)
        || !(1..=8192).contains(&th)
        || !((cols - 1) * tw < w && w <= cols * tw && (rows - 1) * th < h && h <= rows * th)
        || u64::from(tw * cols) * u64::from(th * rows) > 80_000_000
    {
        return None;
    }
    let caps = video::video_capabilities();
    if !caps.has_zscale_tonemap {
        return None;
    }
    let mut stream = tempfile::NamedTempFile::new().ok()?;
    write_annex_b(
        std::io::BufWriter::new(stream.as_file_mut()),
        child(fields, b"hvcC")?,
        data,
        cols * rows,
    )?;
    let mut filters = PQ_TO_SRGB.to_owned();
    if cols * rows > 1 {
        filters.push_str(&format!(",tile={cols}x{rows}"));
    }
    filters.push_str(&format!(",crop={w}:{h}:0:0"));
    let mut cmd = std::process::Command::new(caps.ffmpeg_path.as_ref()?);
    video::hide_console_window(&mut cmd);
    let tile_limit = tw.div_ceil(64) * 64 * th.div_ceil(64) * 64;
    cmd.args([
        "-v",
        "error",
        "-xerror",
        "-threads",
        "1",
        "-filter_threads",
        "2",
        "-max_pixels",
    ])
    .arg(tile_limit.to_string())
    .args(["-f", "hevc", "-i"])
    .arg(stream.path())
    .args([
        "-frames:v",
        "1",
        "-vf",
        &filters,
        "-threads:v",
        "1",
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "-",
    ]);
    let expected = (w * h * 3) as usize;
    let result = truongphoto_core::process::run_command_with_timeout_capped(
        &mut cmd,
        Duration::from_secs(30),
        expected + 1,
    )
    .ok()?;
    if !result.status.success() || result.stdout.len() != expected {
        return None;
    }
    RgbImage::from_raw(w, h, result.stdout)
}
