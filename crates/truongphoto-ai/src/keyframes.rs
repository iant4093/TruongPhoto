use crate::AiError;
use image::RgbImage;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Extracted video keyframe with its exact presentation timestamp in milliseconds.
#[derive(Debug, Clone)]
pub struct SampledKeyframe {
    pub timestamp_ms: i64,
    pub image: RgbImage,
}

fn hide_console_window(cmd: &mut Command) {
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

fn resolve_binary(env_key: &str, name: &str) -> Option<PathBuf> {
    if let Ok(val) = std::env::var(env_key) {
        let p = PathBuf::from(val.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    // The installer ships ffmpeg in its own folder (`<app>\ffmpeg\` on Windows,
    // `Contents/Resources/ffmpeg/` on macOS): look there first, like the rest of the video code.
    for dir in truongphoto_core::process::bundled_resource_dirs("ffmpeg") {
        let bundled = dir.join(&bin_name);
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let mut bundled = vec![dir.join(&bin_name), dir.join("resources").join(&bin_name)];
            if cfg!(target_os = "macos") {
                if let Some(contents_dir) = dir.parent() {
                    bundled.push(contents_dir.join("Resources").join(&bin_name));
                }
            }
            for cand in bundled {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    let mut common_dirs: Vec<PathBuf> = if cfg!(target_os = "macos") {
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
    for dir in &mut common_dirs {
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

fn parse_showinfo_pts_ms(stderr: &str) -> Vec<i64> {
    let mut timestamps = Vec::new();
    for line in stderr.lines() {
        if !line.contains("showinfo") {
            continue;
        }
        if let Some(idx) = line.find("pts_time:") {
            let rest = &line[idx + "pts_time:".len()..];
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-');
            if let Ok(secs) = token.parse::<f64>() {
                if secs.is_finite() {
                    let clamped_ms = (secs.max(0.0) * 1000.0).round() as i64;
                    timestamps.push(clamped_ms);
                }
            }
        }
    }
    timestamps
}

fn probe_duration_ms(ffprobe: &Path, video_path: &Path) -> Option<i64> {
    let mut cmd = Command::new(ffprobe);
    hide_console_window(&mut cmd);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(video_path);
    let out = truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(30),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let secs = text.trim().parse::<f64>().ok()?;
    if secs.is_finite() && secs > 0.0 {
        Some((secs * 1000.0).round() as i64)
    } else {
        None
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new() -> Result<Self, AiError> {
        let path = std::env::temp_dir().join(format!("tp-kf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Scales selected frames down so their longest side is at most 1600 px (the AI working size),
/// keeping smaller videos as they are. Appended after the `select` filter.
pub const KEYFRAME_SCALE_FILTER: &str =
    "scale='if(gt(iw,ih),min(1600,iw),-2)':'if(gt(iw,ih),-2,min(1600,ih))'";

/// Whether a keyframe sampling error was ffmpeg running out of time (retrying the same
/// full-length pass would only time out again).
pub fn is_keyframe_timeout(err: &AiError) -> bool {
    matches!(err, AiError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut)
}

/// Videos longer than this are sampled at evenly spaced points instead of decoded in full.
const LONG_VIDEO_MS: i64 = 10 * 60 * 1000;
/// One frame every this often in a long video (the scene pass keeps one at least every 30 s).
const LONG_VIDEO_SPACING_MS: i64 = 30_000;

/// Times (ms) of `count` evenly spaced frames in a video lasting `duration_ms`, starting at 0.
fn evenly_spaced_times_ms(duration_ms: i64, count: u32) -> Vec<i64> {
    let n = i64::from(count.max(1));
    (0..n).map(|i| i * duration_ms.max(0) / n).collect()
}

/// Samples a long video with one fast seek per frame: decoding hours of video for scene
/// detection takes longer than the time limit allows and keeps a CPU core busy all along.
fn sample_long_video_keyframes(
    ffmpeg: &Path,
    video_path: &Path,
    duration_ms: i64,
    max_frames: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<FrameStream, AiError> {
    let wanted = u32::try_from(duration_ms / LONG_VIDEO_SPACING_MS)
        .unwrap_or(u32::MAX)
        .clamp(1, max_frames);
    let tmp_dir = TempDirGuard::new()?;
    let mut keyframes = Vec::new();
    let mut last_err = None;
    for (i, timestamp_ms) in evenly_spaced_times_ms(duration_ms, wanted)
        .into_iter()
        .enumerate()
    {
        let out = tmp_dir.path().join(format!("kf_{i:03}.jpg"));
        let mut cmd = Command::new(ffmpeg);
        hide_console_window(&mut cmd);
        cmd.args(["-hide_banner", "-loglevel", "error"])
            .args(["-threads", "2", "-filter_threads", "1"])
            .args(truongphoto_core::process::ffmpeg_hw_decode_args())
            .arg("-ss")
            .arg(format!("{:.3}", timestamp_ms as f64 / 1000.0))
            .arg("-i")
            .arg(video_path)
            .args(["-vf", KEYFRAME_SCALE_FILTER, "-frames:v", "1"])
            .arg(&out);
        match truongphoto_core::process::run_command_cancellable(
            &mut cmd,
            std::time::Duration::from_secs(60),
            cancelled,
        ) {
            Ok(res) if res.status.success() && out.is_file() => {
                keyframes.push((out, timestamp_ms));
            }
            Ok(res) => {
                last_err = Some(AiError::ExternalTool(format!(
                    "ffmpeg keyframe at {timestamp_ms} ms failed for {}: {}",
                    video_path.display(),
                    String::from_utf8_lossy(&res.stderr).trim()
                )));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(AiError::Io(e))
            }
            Err(e) => last_err = Some(AiError::Io(e)),
        }
    }
    match (keyframes.is_empty(), last_err) {
        (true, Some(err)) => Err(err),
        _ => Ok(decode_frames(tmp_dir, keyframes.into_iter())),
    }
}

/// Samples scene-change + interval-capped keyframes from `video_path` using `ffmpeg`.
pub type FrameStream = Box<dyn Iterator<Item = Result<SampledKeyframe, AiError>> + Send>;

/// Keep the temporary directory alive only while frames are being consumed.
/// Video analysis needs just the primary frame and one working frame in memory.
pub fn stream_video_keyframes(video_path: &Path, max_frames: u32) -> Result<FrameStream, AiError> {
    stream_video_keyframes_cancellable(video_path, max_frames, &|| false)
}

pub fn stream_video_keyframes_cancellable(
    video_path: &Path,
    max_frames: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<FrameStream, AiError> {
    if max_frames == 0 {
        return Ok(Box::new(std::iter::empty()));
    }
    let ffmpeg = resolve_binary("TP_FFMPEG_PATH", "ffmpeg").ok_or_else(|| {
        AiError::ExternalTool("ffmpeg binary not found on system or TP_FFMPEG_PATH".to_string())
    })?;
    let probed_duration_ms = resolve_binary("TP_FFPROBE_PATH", "ffprobe")
        .and_then(|ffprobe| probe_duration_ms(&ffprobe, video_path));
    if let Some(duration_ms) = probed_duration_ms.filter(|&ms| ms > LONG_VIDEO_MS) {
        return sample_long_video_keyframes(
            &ffmpeg,
            video_path,
            duration_ms,
            max_frames,
            cancelled,
        );
    }

    let tmp_dir = TempDirGuard::new()?;
    let pattern = tmp_dir.path().join("kf_%03d.jpg");

    let mut cmd = Command::new(&ffmpeg);
    hide_console_window(&mut cmd);
    let filter = format!(
        "select='eq(n,0)+gt(scene,0.3)*gte(t-prev_selected_t,5)+gte(t-prev_selected_t,30)',{KEYFRAME_SCALE_FILTER},showinfo"
    );
    cmd.args(["-hide_banner", "-loglevel", "info"])
        .args(["-threads", "2", "-filter_threads", "1"])
        .args(truongphoto_core::process::ffmpeg_hw_decode_args())
        .arg("-i")
        .arg(video_path)
        .args(["-vf", filter.as_str(), "-fps_mode", "vfr", "-frames:v"])
        .arg(max_frames.to_string())
        .arg(&pattern);
    let output = truongphoto_core::process::run_command_cancellable(
        &mut cmd,
        std::time::Duration::from_secs(300),
        cancelled,
    )?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AiError::ExternalTool(format!(
            "ffmpeg keyframe sampling failed for {}: {}",
            video_path.display(),
            stderr.trim()
        )));
    }

    let mut frame_paths: Vec<PathBuf> = std::fs::read_dir(tmp_dir.path())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jpg"))
        .collect();
    frame_paths.sort();

    // Fallback to frame 0 if the select expression yielded zero frames.
    if frame_paths.is_empty() {
        let fallback_out = tmp_dir.path().join("kf_001.jpg");
        let mut fb_cmd = Command::new(&ffmpeg);
        hide_console_window(&mut fb_cmd);
        fb_cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "2",
                "-filter_threads",
                "1",
                "-i",
            ])
            .arg(video_path)
            .args(["-vf", KEYFRAME_SCALE_FILTER, "-frames:v", "1"])
            .arg(&fallback_out);
        let fb_out = truongphoto_core::process::run_command_cancellable(
            &mut fb_cmd,
            std::time::Duration::from_secs(60),
            cancelled,
        )?;
        if fb_out.status.success() && fallback_out.is_file() {
            frame_paths.push(fallback_out);
        }
    }

    if frame_paths.is_empty() {
        return Ok(Box::new(std::iter::empty()));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut pts_ms = parse_showinfo_pts_ms(&stderr);
    if pts_ms.len() > frame_paths.len() {
        pts_ms.truncate(frame_paths.len());
    }
    if pts_ms.len() != frame_paths.len() {
        let duration_ms = probed_duration_ms.unwrap_or_else(|| (frame_paths.len() as i64) * 5_000);
        let n = frame_paths.len();
        pts_ms = (0..n)
            .map(|i| {
                if n <= 1 {
                    0
                } else {
                    (i as i64) * duration_ms / (n as i64)
                }
            })
            .collect();
    }

    Ok(decode_frames(tmp_dir, frame_paths.into_iter().zip(pts_ms)))
}

fn decode_frames(
    tmp_dir: TempDirGuard,
    frames: impl Iterator<Item = (PathBuf, i64)> + Send + 'static,
) -> FrameStream {
    Box::new(frames.map(move |(path, timestamp_ms)| {
        let _guard = &tmp_dir;
        let image = image::open(&path)
            .map_err(|e| AiError::Image(format!("open keyframe {}: {e}", path.display())))?
            .into_rgb8();
        Ok(SampledKeyframe {
            timestamp_ms,
            image,
        })
    }))
}

/// Convenience for callers that explicitly need all frames at once.
pub fn sample_video_keyframes(
    video_path: &Path,
    max_frames: u32,
) -> Result<Vec<SampledKeyframe>, AiError> {
    stream_video_keyframes(video_path, max_frames)?.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evenly_spaced_times_start_at_zero_and_stay_inside_the_video() {
        assert_eq!(
            evenly_spaced_times_ms(1_200_000, 4),
            [0, 300_000, 600_000, 900_000]
        );
        assert_eq!(evenly_spaced_times_ms(1_200_000, 0), [0]);
    }

    #[test]
    fn long_videos_are_sampled_at_evenly_spaced_points() {
        let Some(ffmpeg) = resolve_binary("TP_FFMPEG_PATH", "ffmpeg") else {
            return;
        };
        if resolve_binary("TP_FFPROBE_PATH", "ffprobe").is_none() {
            return;
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let video = dir.path().join("long.mp4");
        // 11 minutes at one tiny frame per second: quick to make, past the 10-minute mark.
        let made = Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=660:size=64x48:rate=1")
            .args(["-pix_fmt", "yuv420p"])
            .arg(&video)
            .status();
        if !made.is_ok_and(|status| status.success()) {
            return;
        }
        let frames = sample_video_keyframes(&video, 8).expect("sample keyframes");
        let times: Vec<i64> = frames.iter().map(|f| f.timestamp_ms).collect();
        assert_eq!(
            times,
            [0, 82_500, 165_000, 247_500, 330_000, 412_500, 495_000, 577_500]
        );
        assert!(frames.iter().all(|f| f.image.dimensions() == (64, 48)));
    }
}
