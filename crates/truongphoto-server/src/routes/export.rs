//! Export: copies the original files of chosen photos into a folder the user picks in the
//! desktop app (for example a USB drive), leaving the library itself untouched.

use crate::error::{ApiJson, AppError};
use crate::extractors::RbacContext;
use crate::routes::media::resolve_original;
use crate::state::AppState;
use axum::{extract::State, Json};
use chrono::Utc;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use truongphoto_core::{ExportRequest, ExportStartedResponse, JobStatus, RbacScope, WsServerEvent};
use truongphoto_db::repo::{self, assets::ExportSource};

const MAX_EXPORT_ASSETS: usize = 20_000;

/// A desktop receipt contains no path, filename, or asset id. The initiating
/// window matches positions to its own de-duplicated selection. Only include
/// items that wrote *nothing*. Retrying a partial pair could make duplicates.
#[derive(Clone, serde::Serialize)]
pub struct ExportReceipt {
    #[serde(skip)]
    owner: String,
    job_id: i64,
    status: JobStatus,
    processed: u64,
    total: u64,
    message: Option<String>,
    skipped: Vec<u16>,
}

impl ExportReceipt {
    fn event(&self) -> WsServerEvent {
        WsServerEvent::JobProgress {
            job_id: self.job_id,
            kind: "export".to_owned(),
            status: self.status,
            processed: self.processed,
            total: Some(self.total),
            message: self.message.clone(),
        }
    }
}

/// Exports use negative ids outside the persistent scanner queue. The last
/// twenty receipts hold at most 20 × 20,000 small indices, even on a full drive.
#[derive(Default)]
pub(crate) struct ExportJobs {
    last: i64,
    active: HashMap<i64, ExportReceipt>,
    /// Expiry deadline and result. No wall-clock changes affect retention.
    recent: VecDeque<(Instant, ExportReceipt)>,
}

impl ExportJobs {
    pub(crate) fn busy(&self) -> bool {
        !self.active.is_empty()
    }

    fn visible(&self) -> impl Iterator<Item = &ExportReceipt> {
        let now = Instant::now();
        self.recent
            .iter()
            .filter(move |(expires, _)| *expires > now)
            .map(|(_, job)| job)
            .chain(self.active.values())
    }

    pub(crate) fn snapshot(&self) -> Vec<WsServerEvent> {
        self.visible().map(ExportReceipt::event).collect()
    }

    fn lookup(&self, id: i64, owner: &str) -> Option<ExportReceipt> {
        self.visible()
            .find(|job| job.job_id == id && job.owner == owner)
            .cloned()
    }

    fn start(&mut self, total: u64, owner: String) -> ExportReceipt {
        self.last = (self.last + 1).max(Utc::now().timestamp_millis());
        let job = ExportReceipt {
            owner,
            job_id: -self.last,
            status: JobStatus::Running,
            processed: 0,
            total,
            message: None,
            skipped: Vec::new(),
        };
        self.update(&job);
        job
    }

    fn update(&mut self, job: &ExportReceipt) -> WsServerEvent {
        if job.status == JobStatus::Running {
            self.active.insert(job.job_id, job.clone());
        } else {
            self.active.remove(&job.job_id);
            if self.recent.len() == 20 {
                self.recent.pop_front();
            }
            self.recent
                .push_back((Instant::now() + Duration::from_secs(1800), job.clone()));
        }
        job.event()
    }
}

const EXPORT_TMP_PREFIX: &str = ".tp-export-";
const TEMP_RANDOM_CHARS: usize = 16;

fn export_temp_name(name: &str) -> bool {
    let Some((process, tag)) = name
        .strip_prefix(EXPORT_TMP_PREFIX)
        .and_then(|s| s.strip_suffix(".tmp"))
        .and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    let Ok(pid) = process.parse::<u32>() else {
        return false;
    };
    // Earlier releases used a decimal sequence after the process id.
    pid != std::process::id()
        && (tag.parse::<u64>().is_ok()
            || (tag.len() == TEMP_RANDOM_CHARS && tag.bytes().all(|b| b.is_ascii_alphanumeric())))
}

/// Only collect old staging files. A shared drive can also be receiving a
/// copy from another computer, and unrelated .tmp files belong to the user.
fn remove_stale_export_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !export_temp_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(info) = entry.metadata() else {
            continue;
        };
        if !info.is_file() {
            continue;
        }
        let time = info.created().or_else(|_| info.modified());
        if time
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= Duration::from_secs(86_400))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Comparable form of `path` for containment checks. Works for folders that don't exist yet
/// and for library folders on a drive that is offline (`\\?\` prefixes are removed, so both
/// sides compare alike).
fn canonical(path: &Path) -> PathBuf {
    truongphoto_core::process::comparable_path(path)
}

struct Staged {
    source: PathBuf,
    temporary: tempfile::TempPath,
}

/// Finish copying all parts of one photo before publishing the first part.
/// Dropping a TempPath also tidies up a failed copy or an unavailable pair.
fn stage(group: &[ExportSource], dir: &Path) -> std::io::Result<Vec<Staged>> {
    let prefix = format!("{EXPORT_TMP_PREFIX}{}-", std::process::id());
    group
        .iter()
        .map(|file| {
            let source =
                resolve_original(&file.root, &file.relative, file.unavailable).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "Original unavailable")
                })?;
            let temporary = tempfile::Builder::new()
                .prefix(&prefix)
                .rand_bytes(TEMP_RANDOM_CHARS)
                .suffix(".tmp")
                .tempfile_in(dir)?
                .into_temp_path();
            let bytes = std::fs::copy(&source, &temporary)?;
            if bytes == 0 || bytes != source.metadata()?.len() {
                return Err(std::io::Error::other("Original changed during export"));
            }
            Ok(Staged { source, temporary })
        })
        .collect()
}

fn filename(source: &Path, ordinal: usize) -> String {
    if ordinal == 1 {
        return source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
    }
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("photo");
    let mut stem = stem.to_owned();
    // Leave room for the same suffix on the photo, clip and RAW.
    while stem.len() > 235 {
        stem.pop();
    }
    let ext = source.extension().and_then(|s| s.to_str());
    match ext {
        Some(ext) => format!("{stem} ({ordinal}).{ext}"),
        None => format!("{stem} ({ordinal})"),
    }
}

#[derive(Default)]
struct ExportNames {
    // Remember where to continue if many folders contain the same name.
    next: HashMap<String, usize>,
}

/// Choose one suffix for all components. An existing IMG.JPG means that
/// both IMG.JPG and IMG.MOV get " (2)". Publish without replacing files,
/// including when two exports race after checking the same destination.
fn publish_group(
    mut parts: Vec<Staged>,
    dir: &Path,
    names: &mut ExportNames,
    copied: &mut u64,
) -> std::io::Result<()> {
    let Some(first) = parts.first() else {
        return Err(std::io::Error::other("Selection is no longer available"));
    };
    let key = filename(&first.source, 1).to_lowercase();
    let next = names.next.entry(key).or_insert(1);
    let mut first = parts.remove(0);
    loop {
        let ordinal = *next;
        *next += 1;
        let target = dir.join(filename(&first.source, ordinal));
        // The first move is atomic. Check the other names before committing it.
        if target.exists()
            || parts
                .iter()
                .any(|p| dir.join(filename(&p.source, ordinal)).exists())
        {
            continue;
        }
        match first.temporary.persist_noclobber(&target) {
            Ok(()) => *copied += 1,
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                first.temporary = err.path;
                continue;
            }
            Err(err) => return Err(err.error),
        }
        for part in parts {
            let target = dir.join(filename(&part.source, ordinal));
            part.temporary
                .persist_noclobber(target)
                .map_err(|err| err.error)?;
            *copied += 1;
        }
        return Ok(());
    }
}

fn copy_selection(
    state: &AppState,
    mut job: ExportReceipt,
    dir: &Path,
    groups: Vec<Vec<ExportSource>>,
) {
    let selected = groups.len();
    let mut names = ExportNames::default();
    let mut copied = 0;
    let mut failed = 0;
    let mut skipped = Vec::new();
    const { assert!(MAX_EXPORT_ASSETS <= u16::MAX as usize) };
    let mut last_report = Instant::now();
    remove_stale_export_temps(dir);
    for (index, group) in groups.into_iter().enumerate() {
        let before = copied;
        if let Err(err) =
            stage(&group, dir).and_then(|parts| publish_group(parts, dir, &mut names, &mut copied))
        {
            if copied == before {
                skipped.push(index as u16);
            }
            failed += 1;
            if failed <= 5 {
                tracing::warn!(error = %err, "Could not export a selected photo");
            }
        }
        if last_report.elapsed() >= Duration::from_millis(250) {
            job.processed = copied;
            let event = state.exports.lock().update(&job);
            let _ = state.ws_tx.send(event);
            last_report = Instant::now();
        }
    }
    job.processed = copied;
    job.skipped = skipped;
    if failed > 0 {
        let unit = if copied == 1 { "file" } else { "files" };
        let partial = if failed > job.skipped.len() {
            " Check partially copied files separately."
        } else {
            ""
        };
        job.status = JobStatus::Failed;
        job.message = Some(format!(
            "Copied {copied} {unit}. Could not finish {failed} of {selected} selected items. Check the originals and destination drive.{partial}"
        ));
    } else {
        job.status = JobStatus::Completed;
    }
    let event = state.exports.lock().update(&job);
    let _ = state.ws_tx.send(event);
}

fn check_desktop(rbac: &RbacContext) -> Result<(), AppError> {
    if !rbac.auth.user.role.is_admin() {
        return Err(AppError::forbidden(
            "Only an administrator can export photos.",
        ));
    }
    let peer = &rbac.auth.peer;
    // The same rule as the desktop sign-in: a direct connection from this computer, never one
    // relayed by Tailscale Serve or another proxy.
    if !peer.is_direct_loopback {
        return Err(AppError::forbidden(
            "Export to a folder is only available in the desktop app on this computer.",
        ));
    }
    Ok(())
}

/// Fallback when the socket drops and on-demand detail for incomplete copies.
/// Selection indices stay off the shared progress stream.
pub async fn receipt(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    axum::extract::Path(job_id): axum::extract::Path<i64>,
) -> Result<Json<ExportReceipt>, AppError> {
    check_desktop(&rbac)?;
    let receipt = state.exports.lock().lookup(job_id, &rbac.auth.user.id);
    receipt.map(Json).ok_or_else(|| {
        AppError::not_found(
            "This export result is no longer available. Check the destination folder.",
        )
    })
}

/// `POST /api/export` (Administrator, desktop app on this computer only): copies originals
/// into `dest_dir` in the background, reporting `job_progress` events of kind `export`.
pub async fn start_export(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<ExportRequest>,
) -> Result<Json<ExportStartedResponse>, AppError> {
    check_desktop(&rbac)?;
    if req.asset_ids.is_empty() || req.asset_ids.len() > MAX_EXPORT_ASSETS {
        return Err(AppError::validation(
            "Choose between 1 and 20,000 photos to export.",
        ));
    }
    let dest = PathBuf::from(req.dest_dir.trim());
    if !dest.is_absolute() {
        return Err(AppError::validation("Choose a folder to export to."));
    }
    // Never write into a library folder (not even to create the destination): the library
    // stays exactly as the user arranged it. Checked before anything is created on disk.
    let folders = state.db.read(repo::folders::library_roots).await?;
    // Paths are resolved off the request threads: a sleeping drive can take seconds to answer.
    let dest = tokio::task::spawn_blocking(move || -> Result<PathBuf, AppError> {
        let inside_library = |dir: &Path| {
            folders
                .iter()
                .any(|f| dir.starts_with(canonical(Path::new(f))))
        };
        let outside_only = || {
            AppError::validation(
                "Choose a folder outside your photo library, so the library itself is not changed.",
            )
        };
        if inside_library(&canonical(&dest)) {
            return Err(outside_only());
        }
        std::fs::create_dir_all(&dest)
            .map_err(|e| AppError::validation(format!("Cannot use that folder: {e}")))?;
        let dest = canonical(&dest);
        if inside_library(&dest) {
            return Err(outside_only());
        }
        Ok(dest)
    })
    .await
    .map_err(|e| AppError::internal(format!("Export check failed: {e}")))??;

    // Read just the physical file records, once for the whole selection.
    // Slow drive checks and copies run after the caller gets a job id.
    let mut ids = req.asset_ids;
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    let groups = state
        .db
        .read(move |conn| {
            repo::assets::export_sources(conn, &RbacScope::AdminAll, &ids, req.include_raw)
        })
        .await?;
    let total = groups.iter().map(|files| files.len() as u64).sum();
    if total == 0 {
        return Err(AppError::conflict(
            "No selected originals are available. Refresh the library and check the selection.",
        ));
    }

    let job = state.exports.lock().start(total, rbac.auth.user.id);
    let job_id = job.job_id;
    let _ = state.ws_tx.send(job.event());
    tokio::task::spawn_blocking(move || copy_selection(&state, job, &dest, groups));

    Ok(Json(ExportStartedResponse {
        job_id,
        total_files: total,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn library_check_resolves_folders_that_do_not_exist_yet() {
        let root = tempfile::tempdir().expect("tempdir");
        let library = root.path().join("All Photos");
        std::fs::create_dir(&library).unwrap();
        let wanted = library.join("new").join("deeper");
        let checked = canonical(&wanted);
        assert!(checked.starts_with(canonical(&library)), "{checked:?}");
        assert!(!wanted.exists(), "the check must not create anything");
        let outside = root.path().join("Exports").join("Trip");
        assert!(!canonical(&outside).starts_with(canonical(&library)));
    }

    #[test]
    fn export_never_overwrites_files_with_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let group = pair(src.path());
        fs::write(dir.path().join("IMG.JPG"), b"previous").unwrap();
        fs::write(dir.path().join("IMG (2).MOV"), b"keep").unwrap();
        let mut names = ExportNames::default();
        let mut copied = 0;
        for _ in 0..2 {
            let files = stage(&group, dir.path()).unwrap();
            publish_group(files, dir.path(), &mut names, &mut copied).unwrap();
        }
        assert_eq!(copied, 4);
        assert_eq!(fs::read(dir.path().join("IMG.JPG")).unwrap(), b"previous");
        assert_eq!(fs::read(dir.path().join("IMG (2).MOV")).unwrap(), b"keep");
        assert!(!dir.path().join("IMG.MOV").exists());
        assert!(!dir.path().join("IMG (2).JPG").exists());
        for n in [3, 4] {
            assert_eq!(
                fs::read(dir.path().join(format!("IMG ({n}).JPG"))).unwrap(),
                b"still"
            );
            assert_eq!(
                fs::read(dir.path().join(format!("IMG ({n}).MOV"))).unwrap(),
                b"motion"
            );
        }
    }

    fn pair(source: &Path) -> Vec<ExportSource> {
        fs::write(source.join("IMG.JPG"), b"still").unwrap();
        fs::write(source.join("IMG.MOV"), b"motion").unwrap();
        ["IMG.JPG", "IMG.MOV"]
            .into_iter()
            .map(|name| ExportSource {
                root: source.to_string_lossy().into_owned(),
                relative: name.to_string(),
                unavailable: false,
            })
            .collect()
    }

    #[test]
    fn unrelated_and_recent_temporary_files_survive_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id().saturating_add(1);
        let recent = format!(".tp-export-{pid}-abcdABCD12345678.tmp");
        assert!(export_temp_name(&recent));
        assert!(export_temp_name(&format!(".tp-export-{pid}-123.tmp")));
        assert!(!export_temp_name(".tp-export-personal.tmp"));
        assert!(!export_temp_name(&format!(".tp-export-{pid}-notes.tmp")));
        assert!(!export_temp_name(&format!(
            ".tp-export-{}-12.tmp",
            std::process::id()
        )));
        fs::write(dir.path().join(&recent), b"active").unwrap();
        fs::write(dir.path().join(".tp-export-personal.tmp"), b"personal").unwrap();
        remove_stale_export_temps(dir.path());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn missing_companions_do_not_leave_partial_copies_or_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let mut group = pair(src.path());
        group[1].unavailable = true;
        assert!(stage(&group, dir.path()).is_err());
        group[1].unavailable = false;
        fs::remove_file(src.path().join("IMG.MOV")).unwrap();
        assert!(stage(&group, dir.path()).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(fs::read(src.path().join("IMG.JPG")).unwrap(), b"still");
    }

    #[test]
    fn simultaneous_exports_get_separate_paired_names() {
        let dir = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let group = pair(src.path());
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    barrier.wait();
                    let files = stage(&group, dir.path()).unwrap();
                    let mut copied = 0;
                    publish_group(files, dir.path(), &mut ExportNames::default(), &mut copied)
                        .unwrap();
                    assert_eq!(copied, 2);
                });
            }
        });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 8);
        for ordinal in 1..=4 {
            for file in &group {
                assert!(dir
                    .path()
                    .join(filename(Path::new(&file.relative), ordinal))
                    .is_file());
            }
        }
    }

    #[test]
    fn only_the_initiating_account_can_recover_skipped_positions() {
        let mut jobs = ExportJobs::default();
        let mut job = jobs.start(4, "initiator".into());
        let id = job.job_id;
        assert!(jobs.lookup(id, "initiator").unwrap().skipped.is_empty());
        assert!(jobs.lookup(id, "other").is_none());
        job.status = JobStatus::Failed;
        job.processed = 1;
        job.skipped = vec![0, 2];
        jobs.update(&job);
        assert!(jobs.lookup(id, "other").is_none());
        let own = serde_json::to_value(jobs.lookup(id, "initiator")).unwrap();
        assert_eq!(own["skipped"], serde_json::json!([0, 2]));
        assert!(own.get("owner").is_none());
        let replay = serde_json::to_value(jobs.snapshot()).unwrap();
        assert!(replay[0].get("skipped").is_none());
        assert!(replay[0].get("owner").is_none());
        // Backdating an Instant by half an hour can predate boot on Windows.
        jobs.recent[0].0 = Instant::now();
        assert!(jobs.lookup(id, "initiator").is_none());
        assert!(jobs.snapshot().is_empty());
    }

    #[test]
    fn concurrent_copies_block_restart_and_replay_recent_receipts_after_reconnection() {
        let mut jobs = ExportJobs::default();
        let mut active = jobs.start(3, "one".into());
        assert!(jobs.busy());
        active.processed = 1;
        let event = jobs.update(&active);
        for _ in 0..22 {
            let mut other = jobs.start(5, "two".into());
            assert!(other.job_id < active.job_id);
            other.processed = 5;
            other.status = JobStatus::Completed;
            jobs.update(&other);
        }
        assert!(jobs.busy());
        assert_eq!(jobs.snapshot().len(), 21);
        assert!(jobs.snapshot().contains(&event));
        active.processed = 2;
        active.status = JobStatus::Failed;
        active.message = Some("One missing".into());
        let failed = jobs.update(&active);
        assert!(!jobs.busy());
        assert_eq!(jobs.snapshot().len(), 20);
        assert_eq!(jobs.snapshot().last(), Some(&failed));
        assert!(!jobs.snapshot().contains(&event));
    }
}
