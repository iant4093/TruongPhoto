use crate::auth::{hash_pin, validate_profile_pin, validate_server_pin, verify_pin};
use crate::backup_scheduler::list_backup_snapshots;
use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use truongphoto_core::{
    AdminUserView, AppSettings, BackupListResponse, PartialAppSettings, Role, WsServerEvent,
};
use truongphoto_db::{repo, BackupResult, DbError};
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct AdminUserListResponse {
    pub items: Vec<AdminUserView>,
}

#[derive(Debug, Serialize)]
pub struct AdminUserResponse {
    pub user: AdminUserView,
}

#[derive(Debug, Deserialize)]
pub struct CreateAdminUserRequest {
    pub username: String,
    pub display_name: String,
    pub role: Role,
    pub profile_pin: String,
    #[serde(default)]
    pub avatar_color: Option<String>,
    #[serde(default)]
    pub allowed_folder_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAdminUserRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub role: Option<Role>,
    #[serde(default)]
    pub profile_pin: Option<String>,
    #[serde(default)]
    pub avatar_color: Option<String>,
    #[serde(default)]
    pub disabled: Option<bool>,
    #[serde(default)]
    pub allowed_folder_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateServerPinRequest {
    pub current_server_pin: String,
    pub new_server_pin: String,
}

/// `GET /api/admin/users` (RequireAdmin).
pub async fn list_users(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<AdminUserListResponse>, AppError> {
    let items = state.db.read(repo::users::list_users_with_acls).await?;
    Ok(Json(AdminUserListResponse { items }))
}

/// `POST /api/admin/users` (RequireAdmin).
pub async fn create_user(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateAdminUserRequest>,
) -> Result<(StatusCode, Json<AdminUserResponse>), AppError> {
    let username = req.username.trim().to_string();
    if username.is_empty() || username.len() > 64 || username.chars().any(char::is_whitespace) {
        return Err(AppError::validation(
            "Username must be 1..=64 non-whitespace characters.",
        ));
    }

    let display_name = req.display_name.trim().to_string();
    if display_name.is_empty() || display_name.len() > 128 {
        return Err(AppError::validation(
            "Display name must be 1..=128 characters.",
        ));
    }

    validate_profile_pin(&req.profile_pin)?;
    let pin_hash = hash_pin(req.profile_pin).await?;

    let avatar_color = req
        .avatar_color
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("#4a4a4a")
        .to_string();

    let user_id = Uuid::new_v4().to_string();
    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let allowed_folder_ids = req.allowed_folder_ids;

    let user_view = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let created = repo::users::create_user(
                &tx,
                &repo::users::CreateUser {
                    id: user_id.clone(),
                    username,
                    display_name,
                    role: req.role,
                    pin_hash,
                    avatar_color,
                },
            )?;

            if !allowed_folder_ids.is_empty() {
                repo::users::replace_user_folder_acls(&tx, &created.id, &allowed_folder_ids)?;
            }
            let effective_acls = repo::users::get_allowed_folder_ids(&tx, &created.id)?;

            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.user.create",
                    target_type: Some("user"),
                    target_id: Some(&created.id),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;

            Ok(AdminUserView {
                id: created.id,
                username: created.username,
                display_name: created.display_name,
                role: created.role,
                avatar_color: created.avatar_color,
                disabled_at_ms: created.disabled_at_ms,
                allowed_folder_ids: effective_acls,
                created_at_ms: created.created_at_ms,
            })
        })
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(AdminUserResponse { user: user_view }),
    ))
}

/// `PATCH /api/admin/users/{id}` (RequireAdmin; blocks demoting/disabling the last active admin -> `409 CONFLICT`).
pub async fn update_user(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(target_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdateAdminUserRequest>,
) -> Result<Json<AdminUserResponse>, AppError> {
    let display_name = match req.display_name {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() || trimmed.len() > 128 {
                return Err(AppError::validation(
                    "Display name must be 1..=128 characters.",
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    let pin_hash = match req.profile_pin {
        Some(pin) => {
            validate_profile_pin(&pin)?;
            Some(hash_pin(pin).await?)
        }
        None => None,
    };

    let avatar_color = req
        .avatar_color
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let actor_id = auth.user.id.clone();
    let actor_session_id = auth.session.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let role_patch = req.role;
    let disabled_patch = req.disabled;
    if req
        .allowed_folder_ids
        .as_ref()
        .is_some_and(|ids| ids.len() > 500)
    {
        return Err(AppError::validation(
            "allowed_folder_ids cannot exceed 500 entries.",
        ));
    }
    let acl_patch = req.allowed_folder_ids;

    let (user_view, access_changed, revoked) = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let Some(existing) = repo::users::get_user_by_id(&tx, &target_id)? else {
                return Err(DbError::NotFound("User not found.".to_string()));
            };

            let currently_active_admin =
                existing.role == Role::Admin && existing.disabled_at_ms.is_none();
            let would_demote = role_patch.is_some_and(|r| r != Role::Admin);
            let would_disable = disabled_patch == Some(true);

            if currently_active_admin && (would_demote || would_disable) {
                let active_admins = repo::users::count_active_admins(&tx)?;
                if active_admins <= 1 {
                    return Err(DbError::Conflict(
                        "Cannot demote or disable the last active administrator.".to_string(),
                    ));
                }
            }

            let pin_changed = pin_hash.is_some();
            let updated = repo::users::update_user(
                &tx,
                &target_id,
                &repo::users::UpdateUser {
                    display_name,
                    role: role_patch,
                    pin_hash,
                    avatar_color,
                    disabled: disabled_patch,
                },
            )?
            .ok_or_else(|| DbError::NotFound("User not found.".to_string()))?;

            if disabled_patch == Some(true) || (pin_changed && target_id != actor_id) {
                let now_ms = Utc::now().timestamp_millis();
                repo::sessions::revoke_sessions_for_user(&tx, &target_id, now_ms)?;
            } else if pin_changed && target_id == actor_id {
                let now_ms = Utc::now().timestamp_millis();
                repo::sessions::revoke_other_sessions_for_user(
                    &tx,
                    &target_id,
                    &actor_session_id,
                    now_ms,
                )?;
            }

            let previous_folders = if let Some(ref folder_ids) = acl_patch {
                let previous = repo::users::get_allowed_folder_ids(&tx, &target_id)?;
                repo::users::replace_user_folder_acls(&tx, &target_id, folder_ids)?;
                Some(previous)
            } else {
                None
            };

            let allowed_folder_ids = repo::users::get_allowed_folder_ids(&tx, &target_id)?;
            let access_changed = updated.role != existing.role
                || (!updated.role.is_admin()
                    && previous_folders.is_some_and(|old| old != allowed_folder_ids));
            let revoked = would_disable || (pin_changed && target_id != actor_id);

            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.user.update",
                    target_type: Some("user"),
                    target_id: Some(&target_id),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;

            Ok((
                AdminUserView {
                    id: updated.id,
                    username: updated.username,
                    display_name: updated.display_name,
                    role: updated.role,
                    avatar_color: updated.avatar_color,
                    disabled_at_ms: updated.disabled_at_ms,
                    allowed_folder_ids,
                    created_at_ms: updated.created_at_ms,
                },
                access_changed,
                revoked,
            ))
        })
        .await?;

    if revoked || access_changed {
        let _ = state.ws_tx.send(WsServerEvent::AccessChanged {
            user_id: user_view.id.clone(),
            revoked,
        });
    }
    Ok(Json(AdminUserResponse { user: user_view }))
}

/// `DELETE /api/admin/users/{id}` (RequireAdmin; blocks deleting last active admin or self -> `409 CONFLICT`).
pub async fn delete_user(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(target_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    if target_id == auth.user.id {
        return Err(AppError::conflict(
            "Cannot delete the currently authenticated administrator.",
        ));
    }

    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());

    let deleted_id = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let Some(existing) = repo::users::get_user_by_id(&tx, &target_id)? else {
                return Err(DbError::NotFound("User not found.".to_string()));
            };

            if existing.role == Role::Admin && existing.disabled_at_ms.is_none() {
                let active_admins = repo::users::count_active_admins(&tx)?;
                if active_admins <= 1 {
                    return Err(DbError::Conflict(
                        "Cannot delete the last active administrator.".to_string(),
                    ));
                }
            }

            repo::users::delete_user(&tx, &target_id)?;
            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.user.delete",
                    target_type: Some("user"),
                    target_id: Some(&target_id),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;
            Ok(target_id)
        })
        .await?;
    let _ = state.ws_tx.send(WsServerEvent::AccessChanged {
        user_id: deleted_id,
        revoked: true,
    });
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/admin/server-pin` (RequireAdmin).
pub async fn update_server_pin(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<UpdateServerPinRequest>,
) -> Result<StatusCode, AppError> {
    if let Err(retry_after_secs) = state
        .rate_limiter
        .check_scoped("admin_server_pin", &auth.peer.rate_key)
    {
        return Err(AppError::rate_limited(retry_after_secs));
    }

    validate_server_pin(&req.new_server_pin)?;

    let stored_hash = state
        .db
        .read(repo::settings::get_server_pin_hash)
        .await?
        .ok_or_else(|| AppError::not_initialized("Server PIN is not configured."))?;

    if !verify_pin(req.current_server_pin, stored_hash).await? {
        if let Some(retry_after_secs) = state
            .rate_limiter
            .record_failure_scoped("admin_server_pin", &auth.peer.rate_key)
        {
            return Err(AppError::rate_limited(retry_after_secs));
        }
        return Err(AppError::unauthorized("Current server PIN is incorrect."));
    }
    state
        .rate_limiter
        .record_success_scoped("admin_server_pin", &auth.peer.rate_key);

    let new_hash = hash_pin(req.new_server_pin).await?;
    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());

    state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            repo::settings::set_server_pin_hash(&tx, &new_hash)?;
            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.server_pin.update",
                    target_type: Some("settings"),
                    target_id: Some("server_pin_hash"),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;

    let next_gate_key = crate::auth::generate_process_key()?;
    state.rotate_gate_key(next_gate_key);

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/admin/settings` (RequireAdmin).
pub async fn get_settings(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<AppSettings>, AppError> {
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;
    Ok(Json(settings))
}

/// `PATCH /api/admin/settings` (RequireAdmin; toggles mDNS live and broadcasts `WsServerEvent::SettingsChanged`).
pub async fn update_settings(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(mut patch): ApiJson<PartialAppSettings>,
) -> Result<Json<AppSettings>, AppError> {
    validate_settings_patch(&patch)?;
    for path_opt in [
        &mut patch.managed_uploads_dir,
        &mut patch.thumbnails_dir,
        &mut patch.cache_dir,
        &mut patch.backup_dir,
        &mut patch.map_pmtiles_dir,
    ] {
        if let Some(p) = path_opt.as_mut() {
            let norm = truongphoto_core::process::normalize_folder_path(p);
            if !norm.is_empty() {
                *p = norm;
            }
        }
    }
    // Only when it actually changes: the settings page sends every storage path on each save.
    // The app writes to and cleans up these folders, so none may contain a library folder.
    let current = {
        let default_paths = state.default_paths.clone();
        state
            .db
            .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
            .await?
    };
    let uploads_changed = patch
        .managed_uploads_dir
        .as_deref()
        .is_some_and(|dir| dir != current.managed_uploads_dir);
    for (label, new, old, is_uploads) in [
        (
            "uploads folder",
            &patch.managed_uploads_dir,
            &current.managed_uploads_dir,
            true,
        ),
        (
            "thumbnails folder",
            &patch.thumbnails_dir,
            &current.thumbnails_dir,
            false,
        ),
        ("cache folder", &patch.cache_dir, &current.cache_dir, false),
        (
            "backup folder",
            &patch.backup_dir,
            &current.backup_dir,
            false,
        ),
    ] {
        let Some(dir) = new.as_deref().filter(|dir| *dir != old) else {
            continue;
        };
        if let Some(problem) = crate::routes::folders::storage_dir_problem_now(
            &state,
            label,
            std::path::Path::new(dir),
            is_uploads,
        )
        .await?
        {
            return Err(AppError::validation(problem));
        }
    }
    // The uploads folder is watched and imported: the other storage folders may not be (or be
    // inside) it, or thumbnails would be imported as photos. Only pairs where something changed
    // are checked, so an older layout never blocks unrelated saves.
    let pick = |new: &Option<String>, old: &String| new.clone().unwrap_or_else(|| old.clone());
    let others: Vec<(&str, String)> = [
        (
            "thumbnails folder",
            &patch.thumbnails_dir,
            &current.thumbnails_dir,
        ),
        ("cache folder", &patch.cache_dir, &current.cache_dir),
        ("backup folder", &patch.backup_dir, &current.backup_dir),
    ]
    .into_iter()
    .filter(|(_, new, old)| uploads_changed || new.as_deref().is_some_and(|d| d != old.as_str()))
    .map(|(label, new, old)| (label, pick(new, old)))
    .collect();
    if let Some(problem) = crate::routes::folders::overlaps_uploads_dir(
        &pick(&patch.managed_uploads_dir, &current.managed_uploads_dir),
        &others,
    ) {
        return Err(AppError::validation(problem));
    }

    let default_paths = state.default_paths.clone();
    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let mdns_changed = patch.mdns_enabled.is_some() || patch.mdns_hostname.is_some();

    let updated = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut settings = repo::settings::load_app_settings(&tx, &default_paths)?;
            let was_pin_locked = settings.desktop_pin_lock;
            settings.apply_partial(patch);
            repo::settings::save_app_settings(&tx, &settings)?;
            // Turning the desktop PIN lock on must lock the desktop now: end the desktop app's
            // automatic sign-ins so the next open asks for a PIN.
            if !was_pin_locked && settings.desktop_pin_lock {
                repo::sessions::revoke_sessions_by_client_kind(
                    &tx,
                    "tauri_desktop",
                    Utc::now().timestamp_millis(),
                )?;
            }
            repo::settings::insert_audit_log(
                &tx,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.settings.update",
                    target_type: Some("settings"),
                    target_id: Some("app_settings"),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            tx.commit()?;
            Ok(settings)
        })
        .await?;

    let mdns = if mdns_changed {
        let state_mdns = Arc::clone(&state);
        let hostname = updated.mdns_hostname.clone();
        let enabled = updated.mdns_enabled;
        // Publish the actual advertised address. Registration can fail even
        // when discovery is enabled, so clients cannot infer it from settings.
        let status = tokio::task::spawn_blocking(move || {
            let mut mdns = state_mdns.mdns.lock();
            mdns.reconfigure(hostname, enabled);
            truongphoto_core::ws::MdnsStatus {
                active: mdns.is_active(),
                url: mdns.mdns_url(),
            }
        })
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "Could not update local discovery");
            truongphoto_core::ws::MdnsStatus {
                active: false,
                url: None,
            }
        });
        Some(status)
    } else {
        None
    };

    // Set up the new uploads folder now, so uploads go there straight away.
    if uploads_changed {
        if let Err(err) = crate::routes::uploads::ensure_managed_uploads_folder(
            &state,
            &updated.managed_uploads_dir,
        )
        .await
        {
            tracing::warn!(error = ?err, "could not set up the new uploads folder");
        }
    }

    let _ = state.ws_tx.send(WsServerEvent::SettingsChanged {
        settings: updated.clone(),
        mdns,
    });

    Ok(Json(updated))
}

/// `POST /api/admin/backup` (RequireAdmin; executes rolling `VACUUM INTO` snapshot backup).
pub async fn trigger_backup(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<BackupResult>, AppError> {
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    let keep_count = usize::try_from(settings.backup_keep_count.max(1)).unwrap_or(7);
    let result = crate::backup_scheduler::create_snapshot(
        &state,
        settings.backup_dir.into(),
        keep_count,
        settings.backup_vectors,
    )
    .await?;

    let actor_id = auth.user.id.clone();
    let ip_addr = Some(auth.peer.ip_string());
    let target_path = result.path.to_string_lossy().into_owned();
    state
        .db
        .write(move |conn| {
            repo::settings::insert_audit_log(
                conn,
                &repo::settings::NewAuditLog {
                    actor_user_id: Some(&actor_id),
                    action: "admin.backup",
                    target_type: Some("backup"),
                    target_id: Some(&target_path),
                    detail_json: "{}",
                    ip_addr: ip_addr.as_deref(),
                },
            )?;
            Ok(())
        })
        .await?;

    Ok(Json(result))
}

/// `GET /api/admin/backups` (RequireAdmin; lists rolling `library-*.db` snapshots newest-first).
pub async fn list_backups(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<BackupListResponse>, AppError> {
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    let backup_dir_path = PathBuf::from(&settings.backup_dir);
    let scan = tokio::task::spawn_blocking(move || list_backup_snapshots(&backup_dir_path))
        .await
        .map_err(|e| AppError::internal(format!("Failed to scan backup directory: {e}")))?;

    let (items, directory_missing) = match scan {
        Ok(items) => (items, false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
        Err(err) => {
            return Err(AppError::internal(format!(
                "Could not read the backup directory. Check the drive and permissions. {err}"
            )))
        }
    };
    Ok(Json(BackupListResponse {
        items,
        directory_missing,
        backup_dir: settings.backup_dir,
        interval_hours: settings.backup_interval_hours,
        keep_count: settings.backup_keep_count,
    }))
}

fn validate_settings_patch(patch: &PartialAppSettings) -> Result<(), AppError> {
    if patch.port == Some(0) {
        return Err(AppError::validation("port must be between 1 and 65535."));
    }
    if patch.cache_limit_gb == Some(0) {
        return Err(AppError::validation("cache_limit_gb must be at least 1."));
    }
    if patch.backup_keep_count == Some(0) {
        return Err(AppError::validation(
            "backup_keep_count must be at least 1.",
        ));
    }
    if patch
        .video_max_frames
        .is_some_and(|frames| !(1..=120).contains(&frames))
    {
        return Err(AppError::validation(
            "video_max_frames must be between 1 and 120.",
        ));
    }
    if let Some(ref host) = patch.mdns_hostname {
        if host.trim().is_empty() {
            return Err(AppError::validation("mdns_hostname cannot be empty."));
        }
    }
    for (label, opt) in [
        ("managed_uploads_dir", &patch.managed_uploads_dir),
        ("thumbnails_dir", &patch.thumbnails_dir),
        ("cache_dir", &patch.cache_dir),
        ("backup_dir", &patch.backup_dir),
    ] {
        if let Some(val) = opt {
            if val.trim().is_empty() {
                return Err(AppError::validation(format!("{label} cannot be empty.")));
            }
        }
    }
    Ok(())
}
