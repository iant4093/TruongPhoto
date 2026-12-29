use crate::error::AppError;
use crate::extractors::RequireContributor;
use crate::ingest::scanner::{ingest_single_file, IngestOrigin};
use crate::state::AppState;
use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    Json,
};
use chrono::{Datelike, Utc};
use std::collections::HashSet;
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
    let mut in_flight = UploadInFlight::new(&state);
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    let mut requested_folder_id: Option<String> = None;
    let mut cached_target_folder: Option<FolderRecord> = None;
    let mut uploaded = Vec::new();
    let mut errors = Vec::new();

    'files: while let Some(mut field) = multipart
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

        // Compute the full content ID as bytes arrive. A retry only has to
        // read the existing file, even for a multi-gigabyte video.
        let mut content = blake3::Hasher::new();
        let mut total_bytes: u64 = 0;
        let mut stream_err: Option<String> = None;

        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    content.update(&chunk);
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
        let received = UploadContent {
            size: total_bytes,
            digest: content.finalize(),
        };
        let mut attempt = 0;
        let dest_path = loop {
            match finalize_upload(&staging_path, &month_dir, &sanitized, received, attempt).await {
                Ok(Finalized::New(dest)) => {
                    staging_guard.disarm();
                    break dest;
                }
                Ok(Finalized::SameAsExisting { path, next }) => {
                    match live_asset_for_file(&state, &target_folder, &path, &mut in_flight).await {
                        Ok(Some(summary)) => {
                            uploaded.push(summary);
                            continue 'files;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(error=?err,"Could not index an existing upload");
                            errors.push(UploadItemError {
                                filename: raw_filename,
                                message: INDEX_RETRY_MESSAGE.into(),
                            });
                            continue 'files;
                        }
                    }
                    // Do not resurrect a trashed upload. A live copy may already
                    // exist under the next name if the phone missed its receipt.
                    attempt = next;
                }
                Err(e) => {
                    errors.push(UploadItemError {
                        filename: raw_filename,
                        message: format!("Failed to finalize upload file: {e}"),
                    });
                    continue 'files;
                }
            }
        };

        // Once the file has its final name the watcher or an editor can
        // already see it. A failed database write must not unlink that path.
        // An identical retry will pick up the saved bytes and finish indexing.
        match live_asset_for_file(&state, &target_folder, &dest_path, &mut in_flight).await {
            Ok(Some(summary)) => uploaded.push(summary),
            Ok(None) => errors.push(UploadItemError {
                filename: raw_filename,
                message: "File saved but not visible. Check its folder and Trash.".into(),
            }),
            Err(err) => {
                tracing::warn!(error = ?err, "Uploaded file saved but indexing failed");
                errors.push(UploadItemError {
                    filename: raw_filename,
                    message: INDEX_RETRY_MESSAGE.into(),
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
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.').trim().trim_end_matches('.');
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
struct UploadInFlight {
    state: Arc<AppState>,
    changed: HashSet<String>,
}

impl UploadInFlight {
    fn new(state: &Arc<AppState>) -> Self {
        state
            .uploads_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            state: Arc::clone(state),
            changed: HashSet::new(),
        }
    }
}

impl Drop for UploadInFlight {
    fn drop(&mut self) {
        self.state
            .uploads_in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        // A phone can disconnect between files. Still let the desktop and
        // other open tabs reload the portion that made it into the library.
        for folder_id in self.changed.drain() {
            let _ = self
                .state
                .ws_tx
                .send(truongphoto_core::WsServerEvent::FolderChanged {
                    folder_id,
                    action: "scanned".into(),
                });
        }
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
    /// Not moved: the existing file matches the full upload.
    SameAsExisting { path: PathBuf, next: u8 },
}

async fn finalize_upload(
    staging_path: &Path,
    dir: &Path,
    filename: &str,
    received: UploadContent,
    start: u8,
) -> Result<Finalized, String> {
    let (staging, dir, name) = (
        staging_path.to_path_buf(),
        dir.to_path_buf(),
        filename.to_string(),
    );
    match tokio::task::spawn_blocking(move || {
        finalize_staging_file_no_overwrite(&staging, &dir, &name, received, start)
    })
    .await
    {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

const INDEX_RETRY_MESSAGE: &str =
    "The file was saved, but indexing failed. Retry this upload or rescan the destination folder.";

/// The visible, not-trashed photo recorded for `path` (indexing it first if needed).
async fn live_asset_for_file(
    state: &Arc<AppState>,
    folder: &FolderRecord,
    path: &Path,
    in_flight: &mut UploadInFlight,
) -> Result<Option<truongphoto_core::AssetSummary>, AppError> {
    let Some(item) = ingest_single_file(state, folder, path, IngestOrigin::Upload)
        .await
        .map_err(|e| AppError::internal(e.to_string()))?
    else {
        return Ok(None);
    };
    if item.changed {
        in_flight.changed.insert(folder.id.clone());
    }
    let asset_id = item.asset_id;
    let summary = state
        .db
        .read(move |conn| repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &asset_id))
        .await?
        .map(|d| d.summary)
        .filter(|s| s.deleted_at_ms.is_none());
    Ok(summary)
}

#[derive(Clone, Copy)]
struct UploadContent {
    size: u64,
    digest: blake3::Hash,
}

impl UploadContent {
    /// A stored fingerprint can cover only the beginning and end of a file.
    /// Before discarding a staged upload, verify the entire existing file.
    /// Keep the upload as a separate file on any read error or size change.
    fn matches(self, path: &Path) -> std::io::Result<bool> {
        use std::io::Read;

        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() != self.size {
            return Ok(false);
        }
        let mut file = std::fs::File::open(path)?.take(self.size.saturating_add(1));
        let mut digest = blake3::Hasher::new();
        let read = std::io::copy(&mut file, &mut digest)?;
        Ok(read == self.size && digest.finalize() == self.digest)
    }
}

/// Create the destination exclusively on both local and removable drives.
fn store_upload(staging: &Path, dest: &Path) -> std::io::Result<()> {
    if let Err(e) = std::fs::hard_link(staging, dest) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(e);
        }
        // Filesystems such as exFAT may not support hard links. Keep the
        // exclusive handle for the entire copy and clean up incomplete files.
        let mut source = std::fs::File::open(staging)?;
        let mut output = std::fs::File::create_new(dest)?;
        if let Err(e) = std::io::copy(&mut source, &mut output) {
            drop(output);
            let _ = std::fs::remove_file(dest);
            return Err(e);
        }
    }
    let _ = std::fs::remove_file(staging);
    Ok(())
}

fn finalize_staging_file_no_overwrite(
    staging_path: &Path,
    dir: &Path,
    filename: &str,
    received: UploadContent,
    start: u8,
) -> std::io::Result<Finalized> {
    let p = Path::new(filename);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("upload");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");

    for attempt in start..16 {
        let candidate = if attempt == 0 {
            dir.join(filename)
        } else {
            // A different file can already own the phone's original name.
            // Try the same alternate name on a retry. A short suffix only
            // locates a candidate, never establishes equality.
            let tag = received.digest.to_hex();
            let short_id = match attempt {
                1 => tag[..8].to_owned(),
                15 => Uuid::new_v4().to_string()[..8].to_owned(),
                _ => format!("{}-{attempt}", &tag[..8]),
            };
            let space = 255usize
                .saturating_sub(1 + short_id.len() + ext.len() + usize::from(!ext.is_empty()));
            // sanitize_upload_filename has already reduced the name to ASCII.
            let stem = stem.get(..space).unwrap_or(stem);
            let unique_name = if ext.is_empty() {
                format!("{stem}_{short_id}")
            } else {
                format!("{stem}_{short_id}.{ext}")
            };
            dir.join(unique_name)
        };

        match store_upload(staging_path, &candidate) {
            Ok(()) => return Ok(Finalized::New(candidate)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if received.matches(&candidate).unwrap_or(false) {
                    return Ok(Finalized::SameAsExisting {
                        path: candidate,
                        next: attempt + 1,
                    });
                }
            }
            Err(e) => return Err(e),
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

    fn stage(dir: &Path, bytes: &[u8]) -> (PathBuf, UploadContent) {
        let p = dir.join(format!("{}.part", Uuid::new_v4()));
        std::fs::write(&p, bytes).unwrap();
        (
            p,
            UploadContent {
                size: bytes.len() as u64,
                digest: blake3::hash(bytes),
            },
        )
    }

    #[test]
    fn upload_keeps_edits_in_the_middle_and_recognizes_both_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = "clip.mp4";
        let initial = vec![1; 256 * 1024];
        let mut edited = initial.clone();
        edited[128 * 1024] = 42;
        let upload = |bytes: &[u8]| {
            let (part, received) = stage(dir, bytes);
            finalize_staging_file_no_overwrite(&part, dir, name, received, 0).unwrap()
        };

        let Finalized::New(first) = upload(&initial) else {
            panic!("expected original");
        };
        let Finalized::New(second) = upload(&edited) else {
            panic!("expected edit");
        };
        assert_ne!(first, second);
        assert!(
            matches!(upload(&initial), Finalized::SameAsExisting { path: p, next: 1 } if p == first)
        );
        assert!(
            matches!(upload(&edited), Finalized::SameAsExisting { path: p, next: 2 } if p == second)
        );
        assert_eq!(std::fs::read(&first).unwrap(), initial);
        assert_eq!(std::fs::read(&second).unwrap(), edited);

        // If the existing asset is in Trash, keep the newly sent file instead.
        let (part, received) = stage(dir, &edited);
        assert!(
            matches!(finalize_staging_file_no_overwrite(&part, dir, name, received, 2).unwrap(),
            Finalized::New(p) if p != first && p != second)
        );
    }

    #[test]
    fn upload_name_leaves_room_for_the_retry_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = format!("{}.jpg", "f".repeat(251));
        std::fs::write(dir.join(&name), b"old").unwrap();
        let (part, received) = stage(dir, b"new");
        let Finalized::New(saved) =
            finalize_staging_file_no_overwrite(&part, dir, &name, received, 0).unwrap()
        else {
            panic!("expected a new file");
        };
        assert_eq!(saved.file_name().unwrap().len(), 255);
        assert_eq!(saved.extension().unwrap(), "jpg");
        let (part, received) = stage(dir, b"new");
        assert!(
            matches!(finalize_staging_file_no_overwrite(&part, dir, &name, received, 0).unwrap(),
            Finalized::SameAsExisting { path, .. } if path == saved)
        );
    }

    #[test]
    fn a_taken_alternate_upload_name_never_overwrites_existing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let data = b"new";
        let name = "frame.jpg";
        let first = dir.join(name);
        let alternate = dir.join(format!("frame_{}.jpg", &blake3::hash(data).to_hex()[..8]));
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&alternate, b"two").unwrap();
        let (part, received) = stage(dir, data);
        let Finalized::New(saved) =
            finalize_staging_file_no_overwrite(&part, dir, name, received, 0).unwrap()
        else {
            panic!("expected a new file");
        };
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&alternate).unwrap(), b"two");
        assert_eq!(std::fs::read(saved).unwrap(), data);
    }

    #[test]
    fn retried_upload_with_same_bytes_is_detected_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (first, original) = stage(dir, b"same photo bytes");
        let Finalized::New(dest) =
            finalize_staging_file_no_overwrite(&first, dir, "IMG_1.jpg", original, 0).unwrap()
        else {
            panic!("first upload should be stored");
        };
        assert_eq!(dest, dir.join("IMG_1.jpg"));

        let (retry, resent) = stage(dir, b"same photo bytes");
        match finalize_staging_file_no_overwrite(&retry, dir, "IMG_1.jpg", resent, 0).unwrap() {
            Finalized::SameAsExisting { path, .. } => assert_eq!(path, dest),
            Finalized::New(p) => panic!("retry stored a copy at {}", p.display()),
        }
        assert!(
            retry.exists(),
            "the caller decides what happens to the staged copy"
        );

        // Different bytes under the same name still get their own file.
        let (other, changed) = stage(dir, b"another photo, same name");
        let Finalized::New(p) =
            finalize_staging_file_no_overwrite(&other, dir, "IMG_1.jpg", changed, 0).unwrap()
        else {
            panic!("different content must be stored");
        };
        assert_ne!(p, dest);
    }
}
