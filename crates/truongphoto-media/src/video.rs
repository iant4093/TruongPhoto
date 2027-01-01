use crate::color::composite_to_rgb;
use crate::MediaError;
use image::RgbImage;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use truongphoto_core::{PlaybackMode, VideoMetaView};

/// Discovered FFmpeg/FFprobe binaries and hardware/filter capabilities.
#[derive(Debug, Clone)]
pub struct VideoCapabilities {
    pub ffmpeg_path: Option<PathBuf>,
    pub ffprobe_path: Option<PathBuf>,
    pub h264_encoder: String,
    /// CPU encoder for a retry. Apple VideoToolbox has its own software mode
    /// when the bundled FFmpeg has neither libx264 nor libopenh264.
    pub software_h264_encoder: String,
    pub has_zscale_tonemap: bool,
}

static VIDEO_CAPS: OnceLock<VideoCapabilities> = OnceLock::new();

/// Prevents flashing black console windows when spawning external CLI tools on Windows, and
/// starts them below normal priority when called from background work.
pub fn hide_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(truongphoto_core::process::helper_creation_flags());
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn resolve_tool_binary(env_key: &str, name: &str) -> Option<PathBuf> {
    if let Ok(val) = std::env::var(env_key) {
        let p = PathBuf::from(val.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sidecar = dir.join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            if sidecar.is_file() {
                return Some(sidecar);
            }
        }
    }

    // Installer-bundled runtime: `<app>\ffmpeg\` on Windows, `Contents/Resources/ffmpeg/` on macOS.
    let bin_file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    for dir in truongphoto_core::process::bundled_resource_dirs("ffmpeg") {
        let bundled = dir.join(&bin_file);
        if bundled.is_file() {
            return Some(bundled);
        }
    }

    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    let mut search_dirs: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
        ]
    } else if cfg!(target_os = "windows") {
        let mut dirs = vec![
            PathBuf::from(r"C:\ffmpeg\bin"),
            PathBuf::from(r"C:\Program Files\ffmpeg\bin"),
            PathBuf::from(r"C:\ProgramData\chocolatey\bin"),
        ];
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            dirs.push(
                PathBuf::from(local_app)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links"),
            );
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            dirs.push(PathBuf::from(profile).join("scoop").join("shims"));
        }
        dirs
    } else {
        vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")]
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            search_dirs.push(dir.join("resources"));
            if cfg!(target_os = "macos") {
                if let Some(contents_dir) = dir.parent() {
                    search_dirs.push(contents_dir.join("Resources"));
                }
            }
        }
    }

    for dir in &search_dirs {
        let candidate = dir.join(&bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_hardware_encoder(enc: &str) -> bool {
    matches!(
        enc,
        "h264_nvenc" | "h264_qsv" | "h264_amf" | "h264_videotoolbox"
    )
}

fn smoke_test_encoder(ffmpeg: &Path, encoder: &str) -> bool {
    let mut cmd = Command::new(ffmpeg);
    hide_console_window(&mut cmd);
    // Probe at 256x256 with the same yuv420p/high/4.2 profile used by HLS so HW encoders with
    // minimum frame sizes (e.g. NVENC/AMF rejecting 64x64) don't false-negative or false-positive.
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:d=0.1",
        "-frames:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        encoder,
        "-profile:v",
        "high",
        "-level:v",
        "4.2",
        "-f",
        "null",
        "-",
    ]);
    truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(15),
    )
    .is_ok_and(|out| out.status.success())
}

// The second column is the exact encoder or filter name. Names can share
// prefixes (libx264rgb, tonemap_opencl) without supporting the same inputs.
fn has_component(listing: &str, name: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}

fn software_encoder(available: &str) -> &'static str {
    ["libx264", "libopenh264", "h264_videotoolbox"]
        .into_iter()
        .find(|name| has_component(available, name))
        .unwrap_or("libx264")
}

// Reusing the same codec name on Mac must still switch the encoder to CPU.
// Both the live clip and HLS fallback also omit hardware decoding.
fn encoder_options(encoder: &str, hardware: bool) -> &'static [&'static str] {
    if encoder == "h264_videotoolbox" && !hardware {
        &["-require_sw", "1"]
    } else {
        &[]
    }
}

/// Returns `(preferred_encoder, software_fallback_encoder)` for H.264.
fn probe_h264_encoder(ffmpeg: &Path) -> (String, String) {
    let preferred: &[&str] = if cfg!(target_os = "macos") {
        &["h264_videotoolbox", "libx264", "libopenh264"]
    } else if cfg!(target_os = "windows") {
        &[
            "h264_nvenc",
            "h264_qsv",
            "h264_amf",
            "libx264",
            "libopenh264",
        ]
    } else {
        &["libx264", "libopenh264"]
    };

    let mut cmd = Command::new(ffmpeg);
    hide_console_window(&mut cmd);
    cmd.args(["-hide_banner", "-encoders"]);
    let Ok(out) = truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(15),
    ) else {
        return ("libx264".to_string(), "libx264".to_string());
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let software = software_encoder(&stdout).to_string();
    for enc in preferred {
        if has_component(&stdout, enc) {
            if is_hardware_encoder(enc) && !smoke_test_encoder(ffmpeg, enc) {
                continue;
            }
            return ((*enc).to_string(), software);
        }
    }
    (software.clone(), software)
}

fn probe_zscale_tonemap(ffmpeg: &Path) -> bool {
    let mut cmd = Command::new(ffmpeg);
    hide_console_window(&mut cmd);
    cmd.args(["-hide_banner", "-filters"]);
    let Ok(out) = truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(15),
    ) else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    has_component(&stdout, "zscale") && has_component(&stdout, "tonemap")
}

/// Discovers and caches FFmpeg/FFprobe binaries and encoding capabilities once per process.
pub fn video_capabilities() -> &'static VideoCapabilities {
    VIDEO_CAPS.get_or_init(|| {
        let ffmpeg_path = resolve_tool_binary("TP_FFMPEG_PATH", "ffmpeg");
        let ffprobe_path = resolve_tool_binary("TP_FFPROBE_PATH", "ffprobe");
        let ((h264_encoder, software_h264_encoder), has_zscale_tonemap) =
            match ffmpeg_path.as_deref() {
                Some(ffmpeg) => (probe_h264_encoder(ffmpeg), probe_zscale_tonemap(ffmpeg)),
                None => (("libx264".to_string(), "libx264".to_string()), false),
            };
        VideoCapabilities {
            ffmpeg_path,
            ffprobe_path,
            h264_encoder,
            software_h264_encoder,
            has_zscale_tonemap,
        }
    })
}

/// Chooses `Direct` HTTP Range vs. `Hls` transcoding based on container, codec, audio, bit depth, and HDR status.
pub fn decide_playback_mode(extension: &str, video_meta: Option<&VideoMetaView>) -> PlaybackMode {
    let ext = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    // WebM fails on iOS Safari; require MP4/M4V + 8-bit SDR H.264 + AAC/MP3 audio for universal Direct playback.
    let direct_container = matches!(ext.as_str(), "mp4" | "m4v");
    if !direct_container {
        return PlaybackMode::Hls;
    }

    let Some(meta) = video_meta else {
        return PlaybackMode::Hls;
    };

    if meta.is_hdr || meta.bit_depth.unwrap_or(8) > 8 {
        return PlaybackMode::Hls;
    }

    let audio_ok = meta
        .audio_codec
        .as_deref()
        .map(|a| {
            let low = a.trim().to_ascii_lowercase();
            low.is_empty() || matches!(low.as_str(), "aac" | "mp3" | "mp4a")
        })
        .unwrap_or(true);
    if !audio_ok {
        return PlaybackMode::Hls;
    }

    let codec = meta
        .video_codec
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(codec.as_str(), "h264" | "avc1") {
        PlaybackMode::Direct
    } else {
        PlaybackMode::Hls
    }
}

fn require_ffmpeg() -> Result<&'static Path, MediaError> {
    video_capabilities()
        .ffmpeg_path
        .as_deref()
        .ok_or_else(|| MediaError::ExternalTool {
            tool: "ffmpeg",
            message: "ffmpeg executable not found in TP_FFMPEG_PATH, sidecar, or PATH".to_string(),
        })
}

/// Extracts a poster frame from a video file using FFmpeg.
pub fn extract_video_poster_frame(src: &Path) -> Result<RgbImage, MediaError> {
    let ffmpeg = require_ffmpeg()?;
    // The second try decodes in software from the start, for files the graphics chip trips on
    // and videos shorter than half a second.
    for (seek, hw_decode) in [(Some("00:00:00.500"), true), (None, false)] {
        let mut cmd = Command::new(ffmpeg);
        hide_console_window(&mut cmd);
        cmd.args(["-v", "error"]);
        if hw_decode {
            cmd.args(truongphoto_core::process::ffmpeg_hw_decode_args());
        }
        if let Some(ts) = seek {
            cmd.args(["-ss", ts]);
        }
        // Downscale inside ffmpeg and hand over uncompressed 8-bit BMP: posters only feed
        // thumbnails (400 px), AI (1600 px) and previews (2048 px), and encoding a full 4K 10-bit
        // frame as a 16-bit PNG made each poster ~5x slower (4K HEVC from mirrorless cameras).
        cmd.arg("-i").arg(src).args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(2048,iw)':'min(2048,ih)':force_original_aspect_ratio=decrease:flags=bilinear,format=rgb24",
            "-f",
            "image2pipe",
            "-vcodec",
            "bmp",
            "-",
        ]);
        let output = truongphoto_core::process::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(30),
        )?;

        if output.status.success() && !output.stdout.is_empty() {
            let dyn_img = image::load_from_memory(&output.stdout).map_err(|e| {
                MediaError::Decode(format!("failed to decode video poster frame: {e}"))
            })?;
            return Ok(composite_to_rgb(dyn_img));
        }
    }

    Err(MediaError::ExternalTool {
        tool: "ffmpeg",
        message: format!("failed to extract poster frame from {}", src.display()),
    })
}

fn dir_size_bytes(dir: &Path) -> Result<u64, MediaError> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

/// Time allowed for one HLS conversion of a video lasting `duration_ms` (0 when unknown): at
/// least 15 minutes, and twice the video's length for longer videos.
fn hls_time_limit(duration_ms: i64) -> std::time::Duration {
    let min = std::time::Duration::from_secs(15 * 60);
    let twice =
        std::time::Duration::from_millis(u64::try_from(duration_ms).unwrap_or(0)).saturating_mul(2);
    min.max(twice)
}

/// Transcodes `src` into an atomic VOD HLS directory (`index.m3u8` + `seg_%04d.ts`), returning
/// total bytes written. `duration_ms` (0 when unknown) sets how long ffmpeg may take.
pub fn transcode_to_hls(
    src: &Path,
    output_dir: &Path,
    is_hdr: bool,
    duration_ms: i64,
) -> Result<u64, MediaError> {
    let caps = video_capabilities();
    let ffmpeg = require_ffmpeg()?;

    let parent = output_dir
        .parent()
        .ok_or_else(|| MediaError::Decode("invalid HLS output directory".to_string()))?;
    std::fs::create_dir_all(parent)?;

    let dir_name = output_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hls");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = parent.join(format!(".{dir_name}.tmp.{}.{nonce}", std::process::id()));
    if tmp_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
    std::fs::create_dir_all(&tmp_dir)?;

    // Cap the LONGEST edge to 1920 (even dimensions) so vertical 4K smartphone videos (2160x3840)
    // scale to 1080x1920 instead of 1920x3414, staying within H.264 Level 4.1 mobile decoder limits.
    const VF_SDR: &str = "scale='if(gte(iw\\,ih)\\,trunc(min(1920\\,iw)/2)*2\\,-2)':'if(gte(iw\\,ih)\\,-2\\,trunc(min(1920\\,ih)/2)*2)',format=yuv420p";
    const VF_HDR_TONEMAP: &str = "scale='if(gte(iw\\,ih)\\,trunc(min(1920\\,iw)/2)*2\\,-2)':'if(gte(iw\\,ih)\\,-2\\,trunc(min(1920\\,ih)/2)*2)',zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

    let use_hdr_vf = is_hdr && caps.has_zscale_tonemap;
    let initial_vf = if use_hdr_vf { VF_HDR_TONEMAP } else { VF_SDR };

    let seg_pattern = tmp_dir.join("seg_%04d.ts");
    let playlist_path = tmp_dir.join("index.m3u8");

    let time_limit = hls_time_limit(duration_ms);
    let run_hls = |encoder: &str, filter: &str, hw_decode: bool| {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let mut cmd = Command::new(ffmpeg);
        hide_console_window(&mut cmd);
        cmd.args(["-y", "-v", "error"]);
        if hw_decode {
            cmd.args(truongphoto_core::process::ffmpeg_hw_decode_args());
        }
        cmd.arg("-i")
            .arg(src)
            .args([
                "-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn", "-vf", filter, "-c:v", encoder,
            ])
            .args(encoder_options(encoder, hw_decode))
            .args([
                "-profile:v",
                "high",
                "-level:v",
                "4.2",
                "-b:v",
                "6M",
                "-maxrate",
                "8M",
                "-bufsize",
                "12M",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "128k",
                "-hls_time",
                "4",
                "-hls_playlist_type",
                "vod",
                "-hls_flags",
                "independent_segments",
                "-hls_segment_filename",
            ])
            .arg(&seg_pattern)
            .arg(&playlist_path);
        truongphoto_core::process::run_command_with_timeout(&mut cmd, time_limit)
    };

    let mut output = match run_hls(&caps.h264_encoder, initial_vf, true) {
        Ok(out) => out,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return Err(MediaError::Io(e));
        }
    };

    // Automatic software fallback (decoding and encoding) if the graphics chip fails at runtime.
    let hw_decode_used = !truongphoto_core::process::ffmpeg_hw_decode_args().is_empty();
    if (!output.status.success() || !playlist_path.is_file())
        && (hw_decode_used || caps.h264_encoder != caps.software_h264_encoder)
    {
        if let Ok(fallback) = run_hls(&caps.software_h264_encoder, initial_vf, false) {
            output = fallback;
        }
    }

    // If HDR zscale tonemapping failed (e.g. missing/unusual colorspace tags), fall back to SDR filter chain.
    if (!output.status.success() || !playlist_path.is_file()) && use_hdr_vf {
        if let Ok(sdr_fallback) = run_hls(&caps.software_h264_encoder, VF_SDR, false) {
            output = sdr_fallback;
        }
    }

    if !output.status.success() || !playlist_path.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(MediaError::ExternalTool {
            tool: "ffmpeg",
            message: if stderr.is_empty() {
                "ffmpeg HLS transcode failed".to_string()
            } else {
                stderr
            },
        });
    }

    let total_bytes = dir_size_bytes(&tmp_dir)?;

    // Safely move aside any existing output_dir first so Windows Defender or an active reader
    // does not leave output_dir half-deleted and break rename().
    let old_backup = if output_dir.exists() {
        let backup = parent.join(format!(".hls.old.{}.{}", std::process::id(), nonce));
        let mut moved = false;
        let attempts = if cfg!(windows) { 5 } else { 1 };
        for attempt in 0..attempts {
            match std::fs::rename(output_dir, &backup) {
                Ok(()) => {
                    moved = true;
                    break;
                }
                Err(_) if attempt + 1 < attempts => {
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt as u64 + 1)));
                }
                Err(_) => break,
            }
        }
        if moved {
            Some(backup)
        } else {
            let _ = std::fs::remove_dir_all(output_dir);
            None
        }
    } else {
        None
    };

    let mut rename_err: Option<std::io::Error> = None;
    let attempts = if cfg!(windows) { 5 } else { 1 };
    for attempt in 0..attempts {
        match std::fs::rename(&tmp_dir, output_dir) {
            Ok(()) => {
                rename_err = None;
                break;
            }
            Err(e) => {
                rename_err = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt as u64 + 1)));
                }
            }
        }
    }

    if let Some(e) = rename_err {
        if let Some(backup) = old_backup {
            let _ = std::fs::rename(&backup, output_dir);
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(MediaError::Io(e));
    }

    if let Some(backup) = old_backup {
        let _ = std::fs::remove_dir_all(&backup);
    }

    Ok(total_bytes)
}

/// Transcodes a short Live Photo clip (`.mov` / HEVC) into a browser-universal H.264/AAC
/// `-movflags +faststart` MP4 at `output_path` atomically.
pub fn transcode_live_clip_to_mp4(src: &Path, output_path: &Path) -> Result<u64, MediaError> {
    let caps = video_capabilities();
    let Some(ffmpeg) = caps.ffmpeg_path.as_deref() else {
        return Err(MediaError::ExternalTool {
            tool: "ffmpeg",
            message: "FFmpeg is not installed on this machine".to_string(),
        });
    };

    let parent = output_path
        .parent()
        .ok_or_else(|| MediaError::ExternalTool {
            tool: "ffmpeg",
            message: "Invalid live proxy output path".to_string(),
        })?;
    std::fs::create_dir_all(parent)?;
    static LIVE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = LIVE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = parent.join(format!(".live-tmp-{}-{seq}.mp4", std::process::id()));

    let run_encode = |encoder: &str, hw_decode: bool| {
        let _ = std::fs::remove_file(&tmp_path);
        let mut cmd = Command::new(ffmpeg);
        hide_console_window(&mut cmd);
        cmd.args(["-y", "-v", "error"]);
        if hw_decode {
            cmd.args(truongphoto_core::process::ffmpeg_hw_decode_args());
        }
        cmd.arg("-i")
            .arg(src)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-sn",
                "-dn",
                "-vf",
                "scale='trunc(iw/2)*2':'trunc(ih/2)*2',format=yuv420p",
                "-c:v",
                encoder,
            ])
            .args(encoder_options(encoder, hw_decode))
            .args([
                "-profile:v",
                "high",
                "-level:v",
                "4.2",
                "-b:v",
                "4M",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "128k",
                "-movflags",
                "+faststart",
            ])
            .arg(&tmp_path);
        truongphoto_core::process::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(60),
        )
    };

    let mut output = match run_encode(&caps.h264_encoder, true) {
        Ok(out) => out,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(MediaError::Io(e));
        }
    };

    let hw_decode_used = !truongphoto_core::process::ffmpeg_hw_decode_args().is_empty();
    if (!output.status.success() || !tmp_path.is_file())
        && (hw_decode_used || caps.h264_encoder != caps.software_h264_encoder)
    {
        if let Ok(fallback) = run_encode(&caps.software_h264_encoder, false) {
            output = fallback;
        }
    }

    if !output.status.success() || !tmp_path.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MediaError::ExternalTool {
            tool: "ffmpeg",
            message: if stderr.is_empty() {
                "ffmpeg Live Photo MP4 transcode failed".to_string()
            } else {
                stderr
            },
        });
    }

    let size_bytes = std::fs::metadata(&tmp_path)?.len();
    if let Err(e) = truongphoto_core::process::rename_with_windows_retry(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MediaError::Io(e));
    }

    Ok(size_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(codec: &str, bit_depth: u8, is_hdr: bool) -> VideoMetaView {
        VideoMetaView {
            duration_ms: 2000,
            video_codec: Some(codec.to_string()),
            bit_depth: Some(bit_depth),
            is_hdr,
            ..Default::default()
        }
    }

    #[test]
    fn software_retry_uses_an_available_encoder_and_disables_apple_hardware() {
        let apple = " V....D h264_videotoolbox VideoToolbox H.264 Encoder\n";
        let windows = " V....D h264_amf AMD AMF\n V....D libopenh264 OpenH264\n";
        let homebrew = format!("{apple} V....D libx264 x264\n");
        assert_eq!(software_encoder(&homebrew), "libx264");
        assert_eq!(software_encoder(windows), "libopenh264");
        let selected = software_encoder(&format!("{apple} V..... libx264rgb RGB only\n"));
        assert_eq!(selected, "h264_videotoolbox");
        assert_eq!(encoder_options(selected, false), ["-require_sw", "1"]);
        assert!(encoder_options(selected, true).is_empty());
        assert!(encoder_options("libopenh264", false).is_empty());
    }

    #[test]
    fn hls_time_limit_grows_with_long_videos() {
        let min = std::time::Duration::from_secs(15 * 60);
        assert_eq!(hls_time_limit(0), min);
        assert_eq!(hls_time_limit(-5), min);
        assert_eq!(hls_time_limit(60_000), min);
        assert_eq!(
            hls_time_limit(3_600_000),
            std::time::Duration::from_secs(2 * 3600)
        );
    }

    #[test]
    fn playback_mode_rules_match_spec() {
        assert_eq!(
            decide_playback_mode("mp4", Some(&sample_meta("h264", 8, false))),
            PlaybackMode::Direct
        );
        // WebM fails in iOS Safari <video>, so route it through HLS transcoding for universal playback.
        assert_eq!(
            decide_playback_mode("webm", Some(&sample_meta("vp9", 8, false))),
            PlaybackMode::Hls
        );
        // MP4 with non-browser audio (e.g. AC-3) also routes through HLS for audio transcoding.
        let mut ac3_meta = sample_meta("h264", 8, false);
        ac3_meta.audio_codec = Some("ac3".to_string());
        assert_eq!(
            decide_playback_mode("mp4", Some(&ac3_meta)),
            PlaybackMode::Hls
        );
        assert_eq!(
            decide_playback_mode("mov", Some(&sample_meta("h264", 8, false))),
            PlaybackMode::Hls
        );
        assert_eq!(
            decide_playback_mode("mp4", Some(&sample_meta("hevc", 10, false))),
            PlaybackMode::Hls
        );
        assert_eq!(
            decide_playback_mode("mp4", Some(&sample_meta("h264", 8, true))),
            PlaybackMode::Hls
        );
        assert_eq!(decide_playback_mode("mp4", None), PlaybackMode::Hls);
    }
}
