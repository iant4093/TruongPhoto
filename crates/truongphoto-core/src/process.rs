//! Cross-platform child-process lifecycle helpers and folder path normalization.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Commit headroom can be much smaller than available RAM plus the
/// configured page file. Check the current process and system limit before
/// starting a chat model with private allocations instead of file mappings.
pub fn available_commit_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: The OS fills this initialized, correctly sized structure synchronously.
        unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
        Some(status.ullAvailPageFile)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Assigns `child` to an app-lifetime Windows Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so spawned helper processes (`llama-server`,
/// `ffmpeg`, `ffprobe`) are terminated by the kernel if TruongPhoto crashes, panics, or is killed.
#[cfg(target_os = "windows")]
pub fn assign_to_kill_on_close_job(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB_HANDLE: OnceLock<isize> = OnceLock::new();
    let job_raw = *JOB_HANDLE.get_or_init(|| unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            return 0;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok.is_err() {
            return 0;
        }
        job.0 as isize
    });

    if job_raw != 0 {
        let job = HANDLE(job_raw as *mut core::ffi::c_void);
        let proc_handle = HANDLE(child.as_raw_handle());
        unsafe {
            let _ = AssignProcessToJobObject(job, proc_handle);
        }
    }
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub fn assign_to_kill_on_close_job(_child: &Child) {}

thread_local! {
    static BACKGROUND_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "macos")]
mod darwin {
    // <pthread/qos.h>, <sys/qos.h>, <sys/resource.h>
    pub const QOS_CLASS_DEFAULT: u32 = 0x15;
    pub const QOS_CLASS_UTILITY: u32 = 0x11;
    pub const QOS_CLASS_UNSPECIFIED: u32 = 0x00;

    extern "C" {
        pub fn qos_class_self() -> u32;
        pub fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
}

/// While alive, the calling thread runs at background priority: on Windows its CPU, disk and
/// memory priority all drop, and on macOS it runs at the "utility" quality of service, so library
/// scans, thumbnails and AI indexing give way to games and whatever else the user is doing; helper
/// tools it starts (ffmpeg, ffprobe) run at a lower priority too on Windows. Nests.
#[must_use = "the thread goes back to normal priority when this is dropped"]
pub struct BackgroundPriority {
    #[cfg(target_os = "windows")]
    entered: bool,
    /// The thread's own QoS class before the outermost guard lowered it.
    #[cfg(target_os = "macos")]
    restore_qos: Option<u32>,
    _not_send: std::marker::PhantomData<*const ()>,
}

/// Puts the calling thread at background priority until the returned guard drops.
pub fn background_priority() -> BackgroundPriority {
    let outermost = BACKGROUND_DEPTH.with(|d| {
        d.set(d.get() + 1);
        d.get() == 1
    });
    #[cfg(target_os = "macos")]
    {
        let restore_qos = if outermost {
            // SAFETY: both act only on the calling thread and take plain integers.
            unsafe {
                let previous = darwin::qos_class_self();
                (darwin::pthread_set_qos_class_self_np(darwin::QOS_CLASS_UTILITY, 0) == 0)
                    .then_some(previous)
            }
        } else {
            None
        };
        BackgroundPriority {
            restore_qos,
            _not_send: std::marker::PhantomData,
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = outermost;
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // Fails when the thread is already in background mode (an outer guard): leave it to that one.
        let entered =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }.is_ok();
        BackgroundPriority {
            entered,
            _not_send: std::marker::PhantomData,
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        BackgroundPriority {
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for BackgroundPriority {
    fn drop(&mut self) {
        BACKGROUND_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.restore_qos {
            // A thread that never had a class of its own can't be set back to "unspecified":
            // the default class is what it ran at.
            let qos = if previous == darwin::QOS_CLASS_UNSPECIFIED {
                darwin::QOS_CLASS_DEFAULT
            } else {
                previous
            };
            // SAFETY: acts only on the calling thread (the guard is not `Send`).
            unsafe {
                let _ = darwin::pthread_set_qos_class_self_np(qos, 0);
            }
        }
        #[cfg(target_os = "windows")]
        if self.entered {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
            };
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
    }
}

/// Keeps the calling thread at background priority for the rest of its life (for threads that
/// only ever do background work, such as the thumbnail and AI helper pools).
pub fn make_current_thread_background() {
    std::mem::forget(background_priority());
}

/// Whether the calling thread is doing background work (inside [`background_priority`]).
pub fn current_thread_is_background() -> bool {
    BACKGROUND_DEPTH.with(|d| d.get() > 0)
}

/// Windows process-creation flags for a helper tool: no console window, and below-normal
/// priority when started from background work.
#[cfg(target_os = "windows")]
pub fn helper_creation_flags() -> u32 {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    if current_thread_is_background() {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    } else {
        CREATE_NO_WINDOW
    }
}

/// Kept for callers: on macOS a helper tool keeps normal priority, because Darwin's background
/// band throttles disk reads so hard that thumbnails from an external drive time out during a
/// big import. Windows lowers helpers with [`helper_creation_flags`] instead.
pub fn lower_helper_priority_if_background(child: &Child) {
    let _ = child;
}

/// ffmpeg arguments, placed before its `-i`, that decode video on the graphics chip where it
/// can (VideoToolbox on macOS, whatever Windows offers: D3D11, DXVA2, CUDA, ...). ffmpeg falls
/// back to its software decoder by itself when the chip can't decode a file, and the decoded
/// frames are copied back to memory, so filters and encoders work as before.
pub fn ffmpeg_hw_decode_args() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["-hwaccel", "videotoolbox"]
    } else if cfg!(target_os = "windows") {
        &["-hwaccel", "auto"]
    } else {
        &[]
    }
}

/// Whether a full-screen game, video or presentation has the screen (Windows' own "busy"
/// state, the one it uses to hold back notifications). Always `false` elsewhere.
pub fn fullscreen_app_running() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Shell::{
            SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE,
            QUNS_RUNNING_D3D_FULL_SCREEN,
        };
        match unsafe { SHQueryUserNotificationState() } {
            Ok(state) => {
                state == QUNS_BUSY
                    || state == QUNS_RUNNING_D3D_FULL_SCREEN
                    || state == QUNS_PRESENTATION_MODE
            }
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Spawns `cmd` with piped stdout/stderr, assigns it to the Windows kill-on-close Job Object,
/// drains pipes without deadlock, and terminates the child if it exceeds `timeout`.
pub fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<Output> {
    run_command_with_timeout_capped(cmd, timeout, DEFAULT_MAX_STDOUT_BYTES)
}

/// Default cap on captured stdout for [`run_command_with_timeout`].
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 64 * 1024 * 1024;

/// Like [`run_command_with_timeout`], keeping at most `max_stdout_bytes` of stdout (for tools that
/// write whole full-resolution images to stdout).
pub fn run_command_with_timeout_capped(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> std::io::Result<Output> {
    run_command_bounded(cmd, timeout, max_stdout_bytes, &|| false)
}

pub fn run_command_cancellable(
    cmd: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Output> {
    run_command_bounded(cmd, timeout, DEFAULT_MAX_STDOUT_BYTES, cancelled)
}

fn read_capped<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(buf.len());
                if remaining > 0 {
                    // Vec normally doubles on growth. A 45 MP RGB image can be
                    // just over 128 MiB. Do not reserve 256 MiB for its last row.
                    let take = n.min(remaining);
                    if take > buf.capacity() - buf.len() && buf.capacity() > max_bytes / 2 {
                        buf.reserve_exact(remaining);
                    }
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    buf
}

fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Output> {
    if cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    assign_to_kill_on_close_job(&child);
    lower_helper_priority_if_background(&child);

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    const MAX_STDERR_BYTES: usize = 16 * 1024 * 1024;

    let stdout_handle = std::thread::spawn(move || {
        stdout_pipe
            .map(|r| read_capped(r, max_stdout_bytes))
            .unwrap_or_default()
    });
    let stderr_handle = std::thread::spawn(move || {
        stderr_pipe
            .map(|r| read_capped(r, MAX_STDERR_BYTES))
            .unwrap_or_default()
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                let stop = cancelled();
                if stop || Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    if stop {
                        return Err(std::io::ErrorKind::Interrupted.into());
                    }
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("subprocess timed out after {}s", timeout.as_secs()),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Directories where an installer-bundled resource folder `sub` (e.g. `"ffmpeg"`, `"maps"`) may
/// live relative to the running executable, most specific first:
/// - Windows installs and dev builds: `<exe dir>/<sub>`
/// - macOS `.app` bundles: `<App>.app/Contents/Resources/<sub>`
pub fn bundled_resource_dirs(sub: &str) -> Vec<std::path::PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let Some(exe_dir) = exe.parent() else {
        return Vec::new();
    };
    let mut dirs = vec![exe_dir.join(sub)];
    if let Some(contents) = exe_dir.parent() {
        dirs.push(contents.join("Resources").join(sub));
    }
    dirs
}

/// Normalizes a filesystem folder path consistently across Windows, macOS, and Linux:
/// - canonicalizes when the directory exists (stripping Windows `\\?\` / `\\?\UNC\` prefixes)
/// - unifies separators (`/` -> `\` on Windows) and uppercases Windows drive letters
/// - strips trailing path separators while preserving `/` and `X:\` drive roots.
pub fn normalize_folder_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let resolved = match std::fs::canonicalize(Path::new(trimmed)) {
        Ok(canon) => strip_windows_verbatim(&canon.to_string_lossy()),
        Err(_) => strip_windows_verbatim(trimmed),
    };

    #[cfg(target_os = "windows")]
    let mut normalized = resolved.replace('/', "\\");
    #[cfg(not(target_os = "windows"))]
    let mut normalized = resolved;

    if normalized.len() <= 1 {
        return normalized;
    }

    // Uppercase Windows drive letter (`c:\photos` -> `C:\photos`).
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_lowercase() && bytes[1] == b':' {
        let upper = (bytes[0] as char).to_ascii_uppercase();
        normalized.replace_range(0..1, &upper.to_string());
    }

    let stripped = normalized.trim_end_matches(['/', '\\']);
    if stripped.len() == 2
        && stripped.as_bytes()[0].is_ascii_alphabetic()
        && stripped.as_bytes()[1] == b':'
    {
        return format!("{stripped}\\");
    }
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

/// Atomically renames `from` to `to`, retrying briefly on Windows where antivirus scanners
/// or recently closed mmap/file handles can transiently hold `ERROR_SHARING_VIOLATION` / `AccessDenied`.
pub fn rename_with_windows_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let attempts = if cfg!(windows) { 5 } else { 1 };
    let mut last_err = None;
    for attempt in 0..attempts {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(50 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::other(format!(
            "rename {} -> {} failed",
            from.display(),
            to.display()
        ))
    }))
}

/// Atomically writes `bytes` to `dest` via a sibling temporary file and [`rename_with_windows_retry`].
pub fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = dest
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent directory"))?;
    std::fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.tmp-{pid}-{seq}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = rename_with_windows_retry(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// A path in a form that can be compared with other paths for "inside or around" checks, even
/// when it doesn't exist yet: the nearest existing folder is resolved (symlinks, `..`, letter
/// case on Windows) and the rest is appended, and the Windows extended-length prefix that
/// resolving adds is removed, so resolved and not-yet-existing paths compare equal.
pub fn comparable_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut existing = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let resolved = loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            break c;
        }
        match existing.file_name().map(|n| n.to_os_string()) {
            Some(name) if existing.pop() => missing.push(name),
            // Nothing along the path exists (an unplugged drive or unreachable share): use it
            // as written; the missing parts are added back below exactly once.
            _ => break existing.clone(),
        }
    };
    let mut out = std::path::PathBuf::from(strip_windows_verbatim(&resolved.to_string_lossy()));
    for part in missing.into_iter().rev() {
        out.push(part);
    }
    out
}

fn strip_windows_verbatim(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        let candidate = format!(r"\\{unc}");
        if candidate.len() < 248 {
            return candidate;
        }
        return path.to_string();
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        // Preserve `\\?\` extended-length prefix for Windows paths >= 248 chars.
        if rest.len() < 248 {
            return rest.to_string();
        }
        return path.to_string();
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn background_priority_nests_and_restores() {
        assert!(!super::current_thread_is_background());
        {
            let _outer = super::background_priority();
            assert!(super::current_thread_is_background());
            {
                let _inner = super::background_priority();
                assert!(super::current_thread_is_background());
            }
            assert!(super::current_thread_is_background());
        }
        assert!(!super::current_thread_is_background());
    }

    #[test]
    fn comparable_path_keeps_paths_on_missing_drives_and_folders_intact() {
        let dir = std::env::temp_dir();
        let missing = dir.join("tp-comparable-missing").join("a").join("b");
        let got = super::comparable_path(&missing);
        assert!(got.ends_with(
            std::path::Path::new("tp-comparable-missing")
                .join("a")
                .join("b")
        ));
        let text = got.to_string_lossy().replace('\\', "/");
        assert!(!text.contains("b/b"), "{text}");
        #[cfg(windows)]
        {
            // A drive letter that doesn't exist resolves nothing: the path comes back unchanged.
            let offline = std::path::Path::new(r"Q:\tp-offline\Photos");
            assert_eq!(super::comparable_path(offline), offline);
            // Existing folders lose the extended-length prefix, so the two forms compare equal.
            assert!(!super::comparable_path(&dir)
                .to_string_lossy()
                .starts_with(r"\\?\"));
        }
    }

    use super::*;

    #[test]
    fn captured_output_is_drained_without_doubling_at_the_limit() {
        use std::io::Cursor;
        let cap = 128 * 1024 + 1;
        let mut pipe = Cursor::new(vec![9; cap + 8000]);
        let bytes = read_capped(&mut pipe, cap);
        assert_eq!(bytes.len(), cap);
        assert_eq!(bytes.last(), Some(&9));
        assert_eq!(pipe.position(), (cap + 8000) as u64);
        assert!(bytes.capacity() < 2 * (cap - 1));
        assert!(read_capped(&b"ignored"[..], 0).is_empty());
        assert_eq!(read_capped(&b"small"[..], cap), b"small");
    }

    #[test]
    fn normalize_folder_path_preserves_roots_and_strips_trailing_slashes() {
        #[cfg(not(windows))]
        assert_eq!(normalize_folder_path("/"), "/");
        #[cfg(windows)]
        assert_eq!(normalize_folder_path("c:/Users/Ian/"), r"C:\Users\Ian");
        assert_eq!(normalize_folder_path(r"d:\"), r"D:\");
        assert_eq!(normalize_folder_path(r"\\?\C:\Users\Ian\"), r"C:\Users\Ian");
        assert_eq!(
            normalize_folder_path(r"\\?\UNC\nas\photos\"),
            r"\\nas\photos"
        );
    }
}
