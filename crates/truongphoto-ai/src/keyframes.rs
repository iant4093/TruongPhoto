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
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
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

/// Samples scene-change + interval-capped keyframes from `video_path` using `ffmpeg`.
///
/// Every frame is decoded (`-skip_frame nokey` would miss scene changes between a video's
/// keyframes, which can be many seconds apart), but frames are written at the working size.
pub fn sample_video_keyframes(
    video_path: &Path,
    max_frames: u32,
) -> Result<Vec<SampledKeyframe>, AiError> {
    if max_frames == 0 {
        return Ok(Vec::new());
    }
    let ffmpeg = resolve_binary("TP_FFMPEG_PATH", "ffmpeg").ok_or_else(|| {
        AiError::ExternalTool("ffmpeg binary not found on system or TP_FFMPEG_PATH".to_string())
    })?;

    let tmp_dir = TempDirGuard::new()?;
    let pattern = tmp_dir.path().join("kf_%03d.jpg");

    let mut cmd = Command::new(&ffmpeg);
    hide_console_window(&mut cmd);
    let filter = format!(
        "select='eq(n,0)+gt(scene,0.3)*gte(t-prev_selected_t,5)+gte(t-prev_selected_t,30)',{KEYFRAME_SCALE_FILTER},showinfo"
    );
    cmd.args(["-hide_banner", "-loglevel", "info", "-i"])
        .arg(video_path)
        .args(["-vf", filter.as_str(), "-fps_mode", "vfr", "-frames:v"])
        .arg(max_frames.to_string())
        .arg(&pattern);
    let output = truongphoto_core::process::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(300),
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
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(video_path)
            .args(["-vf", KEYFRAME_SCALE_FILTER, "-frames:v", "1"])
            .arg(&fallback_out);
        let fb_out = truongphoto_core::process::run_command_with_timeout(
            &mut fb_cmd,
            std::time::Duration::from_secs(60),
        )?;
        if fb_out.status.success() && fallback_out.is_file() {
            frame_paths.push(fallback_out);
        }
    }

    if frame_paths.is_empty() {
        return Ok(Vec::new());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut pts_ms = parse_showinfo_pts_ms(&stderr);
    if pts_ms.len() > frame_paths.len() {
        pts_ms.truncate(frame_paths.len());
    }
    if pts_ms.len() != frame_paths.len() {
        let duration_ms = resolve_binary("TP_FFPROBE_PATH", "ffprobe")
            .and_then(|ffprobe| probe_duration_ms(&ffprobe, video_path))
            .unwrap_or_else(|| (frame_paths.len() as i64) * 5_000);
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

    let mut keyframes = Vec::with_capacity(frame_paths.len());
    for (path, timestamp_ms) in frame_paths.into_iter().zip(pts_ms.into_iter()) {
        let img = image::open(&path)
            .map_err(|e| AiError::Image(format!("open keyframe {}: {e}", path.display())))?
            .to_rgb8();
        keyframes.push(SampledKeyframe {
            timestamp_ms,
            image: img,
        });
    }

    Ok(keyframes)
}
