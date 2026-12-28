use crate::error::AppError;
use crate::extractors::RequireContributor;
use crate::ingest::scanner::ingest_single_file;
use crate::state::AppState;
use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    Json,
};
use chrono::{Datelike, Utc};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use truongphoto_core::{FolderRecord, RbacScope, UploadItemError, UploadResponse};
use truongphoto_db::repo;
use truongphoto_media::{
    classify::{classify_extension, is_ignored_entry, normalized_extension},
    volume::resolve_volume_identity,
};
use uuid::Uuid;

/// `POST /api/uploads` (RequireContributor; streams multipart chunks directly to disk in O(1) RAM).
pub async fn upload_files(
    RequireContributor(auth): RequireContributor,
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<UploadResponse>), AppError> {
    let _in_flight = UploadInFlight::new(&state);
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    let mut requested_folder_id: Option<String> = None;
    let mut cached_target_folder: Option<FolderRecord> = None;
    let mut uploaded = Vec::new();
    let mut errors = Vec::new();

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::validation(format!("Invalid multipart upload payload: {e}")))?
    {
        let field_name = field.name().unwrap_or_default().to_string();
        if field_name == "folder_id" && field.file_name().is_none() {
            // Bounded read (max 256 bytes) because DefaultBodyLimit is disabled for file uploads.
            let mut buf = Vec::with_capacity(64);
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| AppError::validation(format!("Failed to read folder_id field: {e}")))?
            {
                if buf.len().saturating_add(chunk.len()) > 256 {
                    return Err(AppError::validation("folder_id field is too large."));
                }
                buf.extend_from_slice(&chunk);
            }
            let val = String::from_utf8(buf)
                .map_err(|_| AppError::validation("folder_id must be valid UTF-8."))?;
            let trimmed = val.trim().to_string();
            if !trimmed.is_empty() {
                requested_folder_id = Some(trimmed);
                cached_target_folder = None;
            }
            continue;
        }

        let Some(raw_filename) = field.file_name().map(str::to_string) else {
            continue;
        };

        let sanitized = sanitize_upload_filename(&raw_filename);
        let ext_opt = normalized_extension(Path::new(&sanitized));
        let supported = ext_opt.as_deref().and_then(classify_extension).is_some();

        if is_ignored_entry(&sanitized) || !supported {
            // Drain remaining bytes cleanly before reporting per-item error.
            while let Ok(Some(_)) = field.chunk().await {}
            errors.push(UploadItemError {
                filename: raw_filename,
                message: "Unsupported or ignored media file type.".to_string(),
            });
            continue;
        }

        let target_folder = if let Some(ref folder) = cached_target_folder {
            folder.clone()
        } else {
            let folder = resolve_upload_target_folder(
                &state,
                &auth.user.id,
                auth.user.role,
                &settings.managed_uploads_dir,
                requested_folder_id.as_deref(),
            )
            .await?;
            cached_target_folder = Some(folder.clone());
            folder
        };

        let root_dir = PathBuf::from(&target_folder.root_path);
        let staging_dir = root_dir.join(".staging");
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| AppError::internal(format!("Failed to create upload staging dir: {e}")))?;

        let staging_path = staging_dir.join(format!("{}.part", Uuid::new_v4()));
        let mut staging_guard = StagingFileGuard::new(staging_path.clone());
        let mut out_file = tokio::fs::File::create(&staging_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to create staging file: {e}")))?;

        let mut total_bytes: u64 = 0;
        let mut stream_err: Option<String> = None;

        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    total_bytes = total_bytes.saturating_add(chunk.len() as u64);
                    if let Err(e) = out_file.write_all(&chunk).await {
                        stream_err = Some(format!("Failed writing upload chunk: {e}"));
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    stream_err = Some(format!("Failed reading upload stream: {e}"));
                    break;
                }
            }
        }

        if let Some(msg) = stream_err {
            drop(out_file);
            drop(staging_guard);
            errors.push(UploadItemError {
                filename: raw_filename,
                message: msg,
            });
            continue;
        }

        if let Err(e) = out_file.flush().await {
            drop(out_file);
            drop(staging_guard);
            errors.push(UploadItemError {
                filename: raw_filename,
                message: format!("Failed flushing upload file: {e}"),
            });
            continue;
        }
        drop(out_file);

        if total_bytes == 0 {
            drop(staging_guard);
            errors.push(UploadItemError {
                filename: raw_filename,
                message: "Uploaded file is empty (0 bytes).".to_string(),
            });
            continue;
        }

        let now = Utc::now();
        let month_dir = root_dir
            .join(format!("{:04}", now.year()))
            .join(format!("{:02}", now.month()));
        tokio::fs::create_dir_all(&month_dir)
            .await
            .map_err(|e| AppError::internal(format!("Failed to create upload month dir: {e}")))?;

        // A retried upload (the phone never saw the first reply) lands on the same name with the
        // same bytes: report the photo already there instead of adding a `name_<id>` copy.
        let mut finalized = finalize_upload(&staging_path, &month_dir, &sanitized, true).await;
        if let Ok(Finalized::SameAsExisting(existing)) = &finalized {
            if let Some(summary) = live_asset_for_file(&state, &target_folder, existing).await? {
                drop(staging_guard);
                uploaded.push(summary);
                continue;
            }
            finalized = finalize_upload(&staging_path, &month_dir, &sanitized, false).await;
        }
        let dest_path = match finalized {
            Ok(Finalized::New(dest)) => {
                staging_guard.disarm();
                dest
            }
            Ok(Finalized::SameAsExisting(_)) => {
                drop(staging_guard);
                errors.push(UploadItemError {
                    filename: raw_filename,
                    message: "Failed to finalize upload file: name already taken".to_string(),
                });
                continue;
            }
            Err(e) => {
                drop(staging_guard);
                errors.push(UploadItemError {
                    filename: raw_filename,
                    message: format!("Failed to finalize upload file: {e}"),
                });
                continue;
            }
        };

        match ingest_single_file(&state, &target_folder, &dest_path).await {
            Ok(Some(asset_id)) => {
                let aid = asset_id.clone();
                let summary_opt = state
                    .db
                    .read(move |conn| {
                        repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &aid)
                    })
                    .await?
                    .map(|d| d.summary);
                if let Some(summary) = summary_opt {
                    uploaded.push(summary);
                }
            }
            Ok(None) => {
                let _ = tokio::fs::remove_file(&dest_path).await;
                errors.push(UploadItemError {
                    filename: raw_filename,
                    message: "Uploaded file was skipped by media classifier.".to_string(),
                });
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&dest_path).await;
                errors.push(UploadItemError {
                    filename: raw_filename,
                    message: format!("Failed to ingest uploaded file: {e}"),
                });
            }
        }
    }

    Ok((
        StatusCode::CREATED,
        Json(UploadResponse { uploaded, errors }),
    ))
}

async fn resolve_upload_target_folder(
    state: &Arc<AppState>,
    user_id: &str,
    role: truongphoto_core::Role,
    managed_uploads_dir: &str,
    requested_folder_id: Option<&str>,
) -> Result<FolderRecord, AppError> {
    if let Some(fid) = requested_folder_id {
        let fid_owned = fid.to_string();
        let uid = user_id.to_string();
        let (folder_opt, allowed) = state
            .db
            .read(move |conn| {
                let folder = repo::folders::get_folder_by_id(conn, &fid_owned)?;
                let allowed = if role.is_admin() {
                    true
                } else {
                    repo::users::get_allowed_folder_ids(conn, &uid)?
                        .iter()
                        .any(|id| id == &fid_owned)
                };
                Ok((folder, allowed))
            })
            .await?;

        if !allowed {
            return Err(AppError::forbidden(
                "You do not have permission to upload into this folder.",
            ));
        }
        let folder = folder_opt.ok_or_else(|| AppError::not_found("Target folder not found."))?;
        // Uploads never write into library folders: those are read-only to the app.
        if !folder.is_managed_uploads
            || truongphoto_core::process::comparable_path(Path::new(&folder.root_path))
                != truongphoto_core::process::comparable_path(Path::new(managed_uploads_dir))
        {
            return Err(AppError::forbidden(
                "Uploads can only go into the Managed Uploads folder.",
            ));
        }
        if folder.is_offline {
            return Err(AppError::validation("Target folder is currently offline."));
        }
        let folder_root = PathBuf::from(&folder.root_path);
        if !folder_root.is_dir() {
            return Err(AppError::validation(
                "Target folder directory is not accessible.",
            ));
        }
        if let Some(ref expected_uuid) = folder.volume_uuid {
            let root_probe = folder_root.clone();
            let vol = tokio::task::spawn_blocking(move || resolve_volume_identity(&root_probe))
                .await
                .map_err(|e| AppError::internal(format!("Volume lookup panicked: {e}")))?;
            if vol.volume_uuid.as_deref() != Some(expected_uuid.as_str()) {
                return Err(AppError::validation(
                    "Target folder volume does not match the registered drive.",
                ));
            }
        }
        return Ok(folder);
    }

    let folder = ensure_managed_uploads_folder(state, managed_uploads_dir).await?;
    // Managed Uploads holds everyone's uploads, so uploading never grants access to it: a
    // contributor needs an administrator to have given them that folder already.
    if !role.is_admin() {
        let (uid, fid) = (user_id.to_string(), folder.id.clone());
        let allowed = state
            .db
            .read(move |conn| repo::users::get_allowed_folder_ids(conn, &uid))
            .await?;
        if !allowed.iter().any(|id| id == &fid) {
            return Err(AppError::forbidden(
                "Ask an administrator to give you access to the Managed Uploads folder, or upload into a folder you can see.",
            ));
        }
    }
    Ok(folder)
}

/// The shared Managed Uploads folder, created (and watched) if it doesn't exist yet. Also run
/// at startup, so an administrator can give contributors access before anyone has uploaded.
pub(crate) async fn ensure_managed_uploads_folder(
    state: &Arc<AppState>,
    managed_uploads_dir: &str,
) -> Result<FolderRecord, AppError> {
    let normalized_managed_dir =
        truongphoto_core::process::normalize_folder_path(managed_uploads_dir);
    let root_path = PathBuf::from(&normalized_managed_dir);
    if let Some(name) =
        crate::routes::folders::library_folder_overlapping(state, &root_path).await?
    {
        return Err(AppError::validation(format!(
            "The uploads folder contains your library folder \"{name}\". Choose a separate uploads folder in Settings."
        )));
    }
    tokio::fs::create_dir_all(&root_path)
        .await
        .map_err(|e| AppError::internal(format!("Failed to create managed uploads dir: {e}")))?;
    // Mark a folder the app starts out with as its own, so it can be chosen again later.
    let marker_dir = root_path.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if !crate::routes::folders::dir_has_files(&marker_dir) {
            let _ = std::fs::write(
                marker_dir.join(crate::routes::folders::UPLOADS_MARKER),
                b"Folder used by TruongPhoto for uploads.
",
            );
        }
    })
    .await;

    let root_clone = root_path.clone();
    let vol = tokio::task::spawn_blocking(move || resolve_volume_identity(&root_clone))
        .await
        .map_err(|e| AppError::internal(format!("Volume lookup panicked: {e}")))?;

    let root_str = truongphoto_core::process::normalize_folder_path(&normalized_managed_dir);
    let folder = state
        .db
        .write(move |conn| {
            let (folder, _newly_created) = repo::folders::find_or_create_managed_uploads_folder(
                conn,
                &root_str,
                vol.volume_uuid.as_deref(),
                vol.volume_label.as_deref(),
            )?;
            Ok(folder)
        })
        .await?;

    state
        .watcher
        .ensure_watched(state, folder.id.clone(), PathBuf::from(&folder.root_path))
        .await;

    Ok(folder)
}

fn sanitize_upload_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("upload.bin");
    let mut cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.starts_with('.') {
        cleaned.remove(0);
    }
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return "upload.bin".to_string();
    }
    // Prefix Windows reserved DOS device names (CON, PRN, AUX, NUL, COM1-9, LPT1-9) so uploads
    // never fail or open a device handle on Windows.
    let stem_upper = Path::new(trimmed)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .to_ascii_uppercase();
    let is_windows_reserved = matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_windows_reserved {
        format!("file_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// Counts this request in `AppState::uploads_in_flight` until it ends, however it ends.
struct UploadInFlight(Arc<AppState>);

impl UploadInFlight {
    fn new(state: &Arc<AppState>) -> Self {
        state
            .uploads_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(Arc::clone(state))
    }
}

impl Drop for UploadInFlight {
    fn drop(&mut self) {
        self.0
            .uploads_in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct StagingFileGuard {
    path: Option<PathBuf>,
}

impl StagingFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where a staged upload ended up.
enum Finalized {
    /// Moved to this new path.
    New(PathBuf),
    /// Not moved: a file with the same name, size and content fingerprint is already there.
    SameAsExisting(PathBuf),
}

async fn finalize_upload(
    staging_path: &Path,
    dir: &Path,
    filename: &str,
    detect_same: bool,
) -> Result<Finalized, String> {
    let (staging, dir, name) = (
        staging_path.to_path_buf(),
        dir.to_path_buf(),
        filename.to_string(),
    );
    match tokio::task::spawn_blocking(move || {
        finalize_staging_file_no_overwrite(&staging, &dir, &name, detect_same)
    })
    .await
    {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// The visible, not-trashed photo recorded for `path` (indexing it first if needed).
async fn live_asset_for_file(
    state: &Arc<AppState>,
    folder: &FolderRecord,
    path: &Path,
) -> Result<Option<truongphoto_core::AssetSummary>, AppError> {
    let Ok(Some(asset_id)) = ingest_single_file(state, folder, path).await else {
        return Ok(None);
    };
    let summary = state
        .db
        .read(move |conn| repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &asset_id))
        .await?
        .map(|d| d.summary)
        .filter(|s| s.deleted_at_ms.is_none());
    Ok(summary)
}

/// Same size and same partial content hash (first/last 64 KB + size).
fn same_file_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    matches!(
        (
            truongphoto_core::partial_blake3_path(a),
            truongphoto_core::partial_blake3_path(b),
        ),
        (Ok(x), Ok(y)) if x == y
    )
}

fn finalize_staging_file_no_overwrite(
    staging_path: &Path,
    dir: &Path,
    filename: &str,
    detect_same: bool,
) -> std::io::Result<Finalized> {
    let p = Path::new(filename);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("upload");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");

    for attempt in 0..16 {
        let candidate = if attempt == 0 {
            dir.join(filename)
        } else {
            let short_id = &Uuid::new_v4().to_string()[..8];
            let unique_name = if ext.is_empty() {
                format!("{stem}_{short_id}")
            } else {
                format!("{stem}_{short_id}.{ext}")
            };
            dir.join(unique_name)
        };

        let same_as_taken = |candidate: &Path| {
            attempt == 0 && detect_same && same_file_content(staging_path, candidate)
        };
        match std::fs::hard_link(staging_path, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(staging_path);
                return Ok(Finalized::New(candidate));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if same_as_taken(&candidate) {
                    return Ok(Finalized::SameAsExisting(candidate));
                }
                continue;
            }
            Err(_) => {
                // Fallback for filesystems where hard links are unsupported (e.g., exFAT/SMB):
                // reserve the name atomically, then copy, so a second upload with the same name
                // can never replace a file that is already there.
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(file) => drop(file),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        if same_as_taken(&candidate) {
                            return Ok(Finalized::SameAsExisting(candidate));
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                if let Err(e) = std::fs::copy(staging_path, &candidate) {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(e);
                }
                let _ = std::fs::remove_file(staging_path);
                return Ok(Finalized::New(candidate));
            }
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "Could not allocate unique destination filename",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(dir: &Path, bytes: &[u8]) -> PathBuf {
        let p = dir.join(format!("{}.part", Uuid::new_v4()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn retried_upload_with_same_bytes_is_detected_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let first = stage(dir, b"same photo bytes");
        let Finalized::New(dest) =
            finalize_staging_file_no_overwrite(&first, dir, "IMG_1.jpg", true).unwrap()
        else {
            panic!("first upload should be stored");
        };
        assert_eq!(dest, dir.join("IMG_1.jpg"));

        let retry = stage(dir, b"same photo bytes");
        match finalize_staging_file_no_overwrite(&retry, dir, "IMG_1.jpg", true).unwrap() {
            Finalized::SameAsExisting(existing) => assert_eq!(existing, dest),
            Finalized::New(p) => panic!("retry stored a copy at {}", p.display()),
        }
        assert!(
            retry.exists(),
            "the caller decides what happens to the staged copy"
        );

        // Different bytes under the same name still get their own file.
        let other = stage(dir, b"another photo, same name");
        let Finalized::New(p) =
            finalize_staging_file_no_overwrite(&other, dir, "IMG_1.jpg", true).unwrap()
        else {
            panic!("different content must be stored");
        };
        assert_ne!(p, dest);
    }
}
