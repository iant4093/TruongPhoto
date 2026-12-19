//! Export: copies the original files of chosen photos into a folder the user picks in the
//! desktop app (for example a USB drive), leaving the library itself untouched.

use crate::error::{ApiJson, AppError};
use crate::extractors::RbacContext;
use crate::routes::media::resolve_asset_file_path;
use crate::state::AppState;
use axum::{extract::State, Json};
use chrono::Utc;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use truongphoto_core::{
    ExportRequest, ExportStartedResponse, FileRole, JobStatus, RbacScope, WsServerEvent,
};
use truongphoto_db::repo;

const MAX_EXPORT_ASSETS: usize = 20_000;
/// Hidden name for a copy in progress; leftovers from an export cut short are removed by the
/// next export to the same folder.
const EXPORT_TMP_PREFIX: &str = ".tp-export-";

/// Removes copies an earlier run of the app left half-done (closed or crashed mid-copy). Temp
/// names carry the process id, so copies still in progress in this run are never touched.
fn remove_stale_export_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let ours = format!("{EXPORT_TMP_PREFIX}{}-", std::process::id());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(EXPORT_TMP_PREFIX) && name.ends_with(".tmp") && !name.starts_with(&ours)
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

fn canonical_for_check(path: &Path) -> PathBuf {
    truongphoto_core::process::comparable_path(path)
}

/// A file name in `dir` that does not exist yet: `name`, `name (2)`, `name (3)`, ...
fn unique_destination(dir: &Path, name: &str, taken: &mut HashSet<String>) -> PathBuf {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
    let ext = path.extension().and_then(|s| s.to_str());
    let mut n = 1;
    loop {
        let candidate = match (n, ext) {
            (1, _) => name.to_string(),
            (_, Some(ext)) => format!("{stem} ({n}).{ext}"),
            (_, None) => format!("{stem} ({n})"),
        };
        let lower = candidate.to_lowercase();
        if !taken.contains(&lower) && !dir.join(&candidate).exists() {
            taken.insert(lower);
            return dir.join(candidate);
        }
        n += 1;
    }
}

/// Copies `src` into `dir` under `name` or the next free `name (n)`, never replacing a file that
/// already exists (another export may be writing to the same folder at the same time).
fn copy_without_overwriting(
    src: &Path,
    dir: &Path,
    name: &str,
    taken: &mut HashSet<String>,
) -> std::io::Result<PathBuf> {
    // Copy under a hidden temporary name first, so an export cut short (app closed, drive
    // unplugged) never leaves a truncated photo that looks complete.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        "{EXPORT_TMP_PREFIX}{}-{seq}.tmp",
        std::process::id()
    ));
    if let Err(err) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    for _ in 0..1000 {
        let target = unique_destination(dir, name, taken);
        // Reserve the name atomically, then move the finished copy onto it.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(file) => drop(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        }
        if let Err(err) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        return Ok(target);
    }
    let _ = std::fs::remove_file(&tmp);
    Err(std::io::Error::other("no free file name"))
}

/// `POST /api/export` (Administrator, desktop app on this computer only): copies originals
/// into `dest_dir` in the background, reporting `job_progress` events of kind `export`.
pub async fn start_export(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<ExportRequest>,
) -> Result<Json<ExportStartedResponse>, AppError> {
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
    let folders = state
        .db
        .read(|conn| repo::folders::list_folders(conn, &RbacScope::AdminAll))
        .await?;
    // Paths are resolved off the request threads: a sleeping drive can take seconds to answer.
    let dest = tokio::task::spawn_blocking(move || -> Result<PathBuf, AppError> {
        let inside_library = |dir: &Path| {
            folders
                .iter()
                .any(|f| dir.starts_with(canonical(Path::new(&f.root_path))))
        };
        let outside_only = || {
            AppError::validation(
                "Choose a folder outside your photo library, so the library itself is not changed.",
            )
        };
        if inside_library(&canonical_for_check(&dest)) {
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

    // Resolve the files to copy up front so the response can report the total: the records in
    // the database read, the files on disk after it.
    let ids = req.asset_ids.clone();
    let include_raw = req.include_raw;
    let records = state
        .db
        .read(move |conn| {
            let mut out = Vec::new();
            for id in &ids {
                let Some((_, files, folder, _)) =
                    repo::assets::get_asset_with_files(conn, &RbacScope::AdminAll, id)?
                else {
                    continue;
                };
                let wanted: Vec<_> = files
                    .into_iter()
                    .filter(|file| match file.file_role {
                        // A Live Photo's clip goes with its photo (same name, `.mov`), so
                        // Photos and other apps pair them again on import.
                        FileRole::Primary | FileRole::JpegCompanion | FileRole::LiveVideo => true,
                        FileRole::Raw => include_raw,
                        // Inside the primary file itself: nothing separate to copy.
                        FileRole::MotionEmbedded => false,
                    })
                    .collect();
                out.push((folder, wanted));
            }
            Ok(out)
        })
        .await?;
    let sources: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
        records
            .iter()
            .flat_map(|(folder, files)| {
                files
                    .iter()
                    .filter_map(move |file| resolve_asset_file_path(folder, file).ok())
            })
            .collect()
    })
    .await
    .map_err(|e| AppError::internal(format!("Export check failed: {e}")))?;

    let job_id = -Utc::now().timestamp_millis();
    let total = sources.len() as u64;
    let ws = state.ws_tx.clone();
    tokio::task::spawn_blocking(move || {
        let progress = |processed: u64, status: JobStatus, message: Option<String>| {
            let _ = ws.send(WsServerEvent::JobProgress {
                job_id,
                kind: "export".to_string(),
                status,
                processed,
                total: Some(total),
                message,
            });
        };
        remove_stale_export_temps(&dest);
        let mut taken = HashSet::new();
        let mut failed = 0u64;
        for (i, src) in sources.iter().enumerate() {
            let name = src
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("photo")
                .to_string();
            if let Err(err) = copy_without_overwriting(src, &dest, &name, &mut taken) {
                failed += 1;
                tracing::warn!(error = %err, file = %src.display(), "export copy failed");
            }
            let done = i as u64 + 1;
            if done == total || done.is_multiple_of(10) {
                progress(done, JobStatus::Running, None);
            }
        }
        let message = (failed > 0).then(|| format!("{failed} files could not be copied"));
        let status = if failed > 0 && failed == total {
            JobStatus::Failed
        } else {
            JobStatus::Completed
        };
        progress(total, status, message);
    });

    Ok(Json(ExportStartedResponse {
        job_id,
        total_files: total,
    }))
}

#[cfg(test)]
mod tests {
    use super::{canonical, canonical_for_check, unique_destination};
    use std::collections::HashSet;

    #[test]
    fn library_check_resolves_folders_that_do_not_exist_yet() {
        let root = tempfile::tempdir().expect("tempdir");
        let library = root.path().join("All Photos");
        std::fs::create_dir(&library).unwrap();
        let wanted = library.join("new").join("deeper");
        let checked = canonical_for_check(&wanted);
        assert!(checked.starts_with(canonical(&library)), "{checked:?}");
        assert!(!wanted.exists(), "the check must not create anything");
        let outside = root.path().join("Exports").join("Trip");
        assert!(!canonical_for_check(&outside).starts_with(canonical(&library)));
    }

    #[test]
    fn export_never_overwrites_files_with_the_same_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("IMG_1.JPG"), b"x").unwrap();
        let mut taken = HashSet::new();
        let a = unique_destination(dir.path(), "IMG_1.JPG", &mut taken);
        let b = unique_destination(dir.path(), "IMG_1.JPG", &mut taken);
        assert_eq!(a.file_name().unwrap(), "IMG_1 (2).JPG");
        assert_eq!(b.file_name().unwrap(), "IMG_1 (3).JPG");
    }
}
