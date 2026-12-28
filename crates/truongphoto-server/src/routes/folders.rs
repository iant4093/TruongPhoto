use crate::error::{ApiJson, AppError};
use crate::extractors::{RbacContext, RequireAdmin};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use truongphoto_core::{FolderSubfolderView, FolderView, RbacScope, WsServerEvent};
use truongphoto_db::{repo, DbError};
use truongphoto_media::volume::resolve_volume_identity;
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct FolderListResponse {
    pub items: Vec<FolderView>,
}

#[derive(Debug, Serialize)]
pub struct FolderSubfolderListResponse {
    pub items: Vec<FolderSubfolderView>,
}

/// `GET /api/folders/{id}/subfolders` (Authenticated + RbacContext).
pub async fn list_folder_subfolders(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
) -> Result<Json<FolderSubfolderListResponse>, AppError> {
    let scope = rbac.scope;
    let items = state
        .db
        .read(move |conn| repo::stacks::list_folder_subfolders(conn, &scope, &folder_id))
        .await?;
    Ok(Json(FolderSubfolderListResponse { items }))
}

#[derive(Debug, Serialize)]
pub struct FolderResponse {
    pub folder: FolderView,
}

#[derive(Debug, Deserialize)]
pub struct CreateFolderRequest {
    pub name: String,
    pub root_path: String,
    #[serde(default)]
    pub allow_disk_delete: bool,
    #[serde(default)]
    pub is_managed_uploads: bool,
}

#[derive(Debug, Deserialize)]
pub struct UpdateFolderRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub allow_disk_delete: Option<bool>,
    #[serde(default)]
    pub is_managed_uploads: Option<bool>,
}

/// `GET /api/folders` (Authenticated + RbacContext).
pub async fn list_folders(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<FolderListResponse>, AppError> {
    let scope = rbac.scope;
    let items = state
        .db
        .read(move |conn| repo::folders::list_folders(conn, &scope))
        .await?;
    Ok(Json(FolderListResponse { items }))
}

/// `POST /api/folders` (RequireAdmin).
pub async fn create_folder(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateFolderRequest>,
) -> Result<(StatusCode, Json<FolderResponse>), AppError> {
    let name = req.name.trim().to_string();
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::validation(
            "Folder name must be 1..=128 characters.",
        ));
    }
    if req.is_managed_uploads {
        // The uploads folder is created by the app from the uploads setting; marking a library
        // folder as the uploads target would let uploads write into it.
        return Err(AppError::validation(
            "The Managed Uploads folder is set up automatically from the uploads folder setting.",
        ));
    }

    let root_path = normalize_folder_path(&req.root_path);
    if root_path.is_empty() {
        return Err(AppError::validation("root_path cannot be empty."));
    }
    let path_obj = Path::new(&root_path);
    if !path_obj.exists() || !path_obj.is_dir() {
        return Err(AppError::validation(
            "root_path must refer to an existing directory.",
        ));
    }

    // A folder inside (or containing) another library folder would give the same files two
    // assets: one could be trashed and emptied while the other is kept.
    let existing = state
        .db
        .read(|conn| repo::folders::list_folders(conn, &truongphoto_core::RbacScope::AdminAll))
        .await?;
    let canon = |p: &Path| truongphoto_core::process::comparable_path(p);
    let new_root = canon(path_obj);
    if let Some(other) = existing.iter().find(|f| {
        let other = canon(Path::new(&f.root_path));
        // A library folder around the uploads folder is fine (scans skip it); anything else
        // overlapping would give the same files two records.
        if f.is_managed_uploads && other.starts_with(&new_root) {
            return false;
        }
        other.starts_with(&new_root) || new_root.starts_with(&other)
    }) {
        return Err(AppError::validation(format!(
            "This folder overlaps \"{}\", which is already in your library. Choose a folder that is neither inside nor around it.",
            other.name
        )));
    }

    // Nor inside the app's own storage, which the app writes to and cleans up.
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;
    for dir in [
        settings.thumbnails_dir.as_str(),
        settings.cache_dir.as_str(),
        settings.backup_dir.as_str(),
    ] {
        if !dir.is_empty() && new_root.starts_with(canon(Path::new(dir))) {
            return Err(AppError::validation(format!(
                "This folder is inside the app's own storage folder ({dir}). Choose a folder with your photos instead."
            )));
        }
    }

    let vol = resolve_volume_identity(path_obj);
    let folder_id = Uuid::new_v4().to_string();
    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());

    let folder_id_for_db = folder_id.clone();
    let root_path_for_watch = PathBuf::from(&root_path);
    let view = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            repo::folders::create_folder(
                &tx,
                &repo::folders::CreateFolder {
                    id: folder_id_for_db.clone(),
                    name,
                    root_path,
                    volume_uuid: vol.volume_uuid,
                    volume_label: vol.volume_label,
                    is_managed_uploads: false,
                    allow_disk_delete: req.allow_disk_delete,
                },
            )?;
            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "folder.create",
                    target_type: Some("folder"),
                    target_id: Some(&folder_id_for_db),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            let view = repo::folders::get_folder_view_by_id(&tx, &folder_id_for_db)?
                .ok_or_else(|| DbError::NotFound("created folder not found".to_string()))?;
            tx.commit()?;
            Ok(view)
        })
        .await?;

    state
        .watcher
        .ensure_watched(&state, folder_id.clone(), root_path_for_watch)
        .await;
    // Bring in the photos already there, without waiting for a Scan Now press.
    if let Err(err) = state
        .scanner
        .enqueue_folder_scan(&state, folder_id.clone())
        .await
    {
        tracing::warn!(error = ?err, "could not start the first scan of a new folder");
    }

    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id,
        action: "created".to_string(),
    });

    Ok((StatusCode::CREATED, Json(FolderResponse { folder: view })))
}

/// `PATCH /api/folders/{id}` (RequireAdmin).
pub async fn update_folder(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdateFolderRequest>,
) -> Result<Json<FolderResponse>, AppError> {
    if req.is_managed_uploads.is_some() {
        return Err(AppError::validation(
            "The Managed Uploads folder is set up automatically from the uploads folder setting.",
        ));
    }
    let name = match req.name {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() || trimmed.len() > 128 {
                return Err(AppError::validation(
                    "Folder name must be 1..=128 characters.",
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let fid_for_db = folder_id.clone();

    let view = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let updated = repo::folders::update_folder(
                &tx,
                &fid_for_db,
                &repo::folders::UpdateFolder {
                    name,
                    allow_disk_delete: req.allow_disk_delete,
                    ..Default::default()
                },
            )?;
            if updated.is_none() {
                return Err(DbError::NotFound("Watched folder not found.".to_string()));
            }
            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "folder.update",
                    target_type: Some("folder"),
                    target_id: Some(&fid_for_db),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            let view = repo::folders::get_folder_view_by_id(&tx, &fid_for_db)?
                .ok_or_else(|| DbError::NotFound("Watched folder not found.".to_string()))?;
            tx.commit()?;
            Ok(view)
        })
        .await?;

    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id,
        action: "updated".to_string(),
    });

    Ok(Json(FolderResponse { folder: view }))
}

/// `DELETE /api/folders/{id}` (RequireAdmin; removes DB row and derived caches/vectors only, never deletes user originals).
pub async fn delete_folder(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let fid_for_db = folder_id.clone();
    // Stop filesystem watching and wait for any in-flight scan of this folder to finish
    // BEFORE deleting DB records so a concurrent scan cannot re-insert rows mid-delete.
    state.watcher.unwatch_folder(&folder_id);
    // A scan of this folder stops at its next file rather than running to the end.
    state.scanner.cancel_folder_scans(&folder_id);
    let folder_lock = state.scanner.folder_lock(&folder_id);
    let _folder_guard = folder_lock.lock().await;

    let default_paths = state.default_paths.clone();
    let faces_idx = Arc::clone(state.ai.faces_index());
    let now_ms = Utc::now().timestamp_millis();

    let (cleanup, thumbnails_dir, cache_dir) = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;

            let folder_asset_ids: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM assets WHERE folder_id = ?1")?;
                let rows = stmt
                    .query_map([&fid_for_db], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };

            let artifacts =
                crate::ingest::trash_gc::collect_artifacts_for_assets(&tx, &folder_asset_ids)?;
            let settings = repo::settings::load_app_settings(&tx, &default_paths)?;

            let deleted = repo::folders::delete_folder(&tx, &fid_for_db)?;
            if !deleted {
                return Err(DbError::NotFound("Watched folder not found.".to_string()));
            }

            // Recompute or prune centroids for people whose faces belonged to the deleted folder.
            for pid in &artifacts.affected_people {
                let _ =
                    crate::routes::people::recompute_person_centroid(&tx, &faces_idx, pid, now_ms);
            }

            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "folder.delete",
                    target_type: Some("folder"),
                    target_id: Some(&fid_for_db),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;
            Ok((
                artifacts,
                PathBuf::from(settings.thumbnails_dir),
                PathBuf::from(settings.cache_dir),
            ))
        })
        .await?;

    // A startup registration may have reserved this folder while its
    // removal was waiting for a running scan to finish.
    state.watcher.unwatch_folder(&folder_id);

    crate::ingest::trash_gc::reap_cleanup_artifacts(
        Arc::clone(&state.ai),
        thumbnails_dir,
        cache_dir,
        cleanup,
    )
    .await;

    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id,
        action: "deleted".to_string(),
    });

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
pub struct ScanFolderResponse {
    pub job_id: i64,
    pub folder_id: String,
}

#[derive(Debug, Serialize)]
pub struct ScanAllResponse {
    pub job_ids: Vec<i64>,
}

/// `POST /api/folders/{id}/scan` (RequireAdmin; 202 Accepted).
pub async fn scan_folder(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
) -> Result<(StatusCode, Json<ScanFolderResponse>), AppError> {
    let job_id = state
        .scanner
        .enqueue_folder_scan(&state, folder_id.clone())
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(ScanFolderResponse { job_id, folder_id }),
    ))
}

/// `POST /api/folders/scan-all` (RequireAdmin; 202 Accepted).
pub async fn scan_all_folders(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<ScanAllResponse>), AppError> {
    let folders = state
        .db
        .read(|conn| repo::folders::list_folders(conn, &RbacScope::AdminAll))
        .await?;

    let mut job_ids = Vec::with_capacity(folders.len());
    for folder in folders {
        let job_id = state.scanner.enqueue_folder_scan(&state, folder.id).await?;
        job_ids.push(job_id);
    }

    Ok((StatusCode::ACCEPTED, Json(ScanAllResponse { job_ids })))
}

fn normalize_folder_path(raw: &str) -> String {
    truongphoto_core::process::normalize_folder_path(raw)
}

/// Hidden file marking a folder the app set up for uploads (files there may be removed when Trash
/// is emptied), so it can be chosen again later even though it isn't empty.
pub(crate) const UPLOADS_MARKER: &str = ".truongphoto-uploads";

/// Whether `dir` holds anything besides system clutter and the uploads marker.
pub(crate) fn dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            !matches!(
                name.as_str(),
                "desktop.ini" | "thumbs.db" | ".ds_store" | UPLOADS_MARKER
            )
        })
    })
}

/// Why `dir` can't be one of the app's own storage folders (uploads, thumbnails, cache, backup),
/// given the library folders' `(name, root)`. The app writes to and cleans up these folders, so
/// none may contain library photos: not as a parent of a library folder, and not as an existing
/// photo folder inside one. Uploads must also start out empty (or be one the app set up), since
/// files there are moved to the Recycle Bin when Trash is emptied.
pub(crate) fn storage_dir_problem(
    label: &str,
    dir: &Path,
    is_uploads: bool,
    library: &[(String, PathBuf)],
) -> Option<String> {
    let canon = |p: &Path| truongphoto_core::process::comparable_path(p);
    let wanted = canon(dir);
    if let Some((name, _)) = library
        .iter()
        .find(|(_, root)| canon(root).starts_with(&wanted))
    {
        return Some(format!(
            "The {label} can't contain your library folder \"{name}\". Choose a separate folder."
        ));
    }
    if !dir_has_files(dir) {
        return None;
    }
    if let Some((name, _)) = library
        .iter()
        .find(|(_, root)| wanted.starts_with(canon(root)))
    {
        return Some(format!(
            "The {label} is inside your library folder \"{name}\" and already has files in it. Choose a new or empty folder."
        ));
    }
    if is_uploads && !dir.join(UPLOADS_MARKER).exists() {
        let system_trash = crate::ingest::trash_gc::SYSTEM_TRASH;
        return Some(format!(
            "The {label} already has files in it. Choose a new or empty folder: files there are moved to {system_trash} when Trash is emptied."
        ));
    }
    None
}

/// Why one of `others` (`(label, folder)`) can't sit beside the uploads folder `uploads`: the
/// uploads folder is watched and imported, so no other storage folder may be, contain or sit
/// inside it.
pub(crate) fn overlaps_uploads_dir(uploads: &str, others: &[(&str, String)]) -> Option<String> {
    let canon = |s: &str| truongphoto_core::process::comparable_path(Path::new(s));
    let uploads = canon(uploads);
    others.iter().find_map(|(label, dir)| {
        let other = canon(dir);
        (other.starts_with(&uploads) || uploads.starts_with(&other))
            .then(|| format!("The {label} and the uploads folder must be separate folders."))
    })
}

/// [`storage_dir_problem`] against the library folders in the database.
pub(crate) async fn storage_dir_problem_now(
    state: &AppState,
    label: &str,
    dir: &Path,
    is_uploads: bool,
) -> Result<Option<String>, AppError> {
    let folders = state
        .db
        .read(|conn| repo::folders::list_folders(conn, &RbacScope::AdminAll))
        .await?;
    let library: Vec<(String, PathBuf)> = folders
        .into_iter()
        .filter(|f| !f.is_managed_uploads)
        .map(|f| (f.name, PathBuf::from(f.root_path)))
        .collect();
    let label = label.to_string();
    let dir = dir.to_path_buf();
    // Resolving paths can touch slow or offline drives: keep it off the request threads.
    tokio::task::spawn_blocking(move || storage_dir_problem(&label, &dir, is_uploads, &library))
        .await
        .map_err(|e| AppError::internal(format!("Folder check failed: {e}")))
}

/// The name of a photo-library folder (not Managed Uploads) that sits inside `path` (or is it).
/// The uploads folder must never contain library photos: they would get a second, deletable
/// record. (Uploads *inside* a library folder are fine: library scans skip that folder.)
pub(crate) async fn library_folder_overlapping(
    state: &AppState,
    path: &Path,
) -> Result<Option<String>, AppError> {
    let folders = state
        .db
        .read(|conn| repo::folders::list_folders(conn, &RbacScope::AdminAll))
        .await?;
    let wanted = path.to_path_buf();
    // Resolving paths can touch slow or offline drives: keep it off the request threads.
    tokio::task::spawn_blocking(move || {
        let canon = |p: &Path| truongphoto_core::process::comparable_path(p);
        let wanted = canon(&wanted);
        folders
            .iter()
            .filter(|f| !f.is_managed_uploads)
            .find(|f| canon(Path::new(&f.root_path)).starts_with(&wanted))
            .map(|f| f.name.clone())
    })
    .await
    .map_err(|e| AppError::internal(format!("Folder check failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::{storage_dir_problem, UPLOADS_MARKER};
    use std::path::PathBuf;

    #[test]
    fn storage_folders_never_hold_library_photos() {
        let root = tempfile::tempdir().expect("tempdir");
        let library = root.path().join("All Photos");
        let phone = library.join("Phone Backup");
        std::fs::create_dir_all(&phone).unwrap();
        std::fs::write(phone.join("IMG_1.JPG"), b"x").unwrap();
        let libs: Vec<(String, PathBuf)> = vec![("All Photos".into(), library.clone())];

        // Containing the library, or an existing photo folder inside it: refused.
        assert!(storage_dir_problem("cache folder", root.path(), false, &libs).is_some());
        assert!(storage_dir_problem("uploads folder", &phone, true, &libs).is_some());
        assert!(storage_dir_problem("cache folder", &phone, false, &libs).is_some());
        // A new or empty folder inside the library is fine (scans skip it).
        let fresh = library.join(".truongphoto");
        assert!(storage_dir_problem("uploads folder", &fresh, true, &libs).is_none());

        // Uploads elsewhere must start out empty, unless the app set the folder up itself.
        let other = root.path().join("Old Stuff");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("doc.pdf"), b"x").unwrap();
        assert!(storage_dir_problem("uploads folder", &other, true, &libs).is_some());
        assert!(storage_dir_problem("backup folder", &other, false, &libs).is_none());
        std::fs::write(other.join(UPLOADS_MARKER), b"").unwrap();
        assert!(storage_dir_problem("uploads folder", &other, true, &libs).is_none());
    }
}
