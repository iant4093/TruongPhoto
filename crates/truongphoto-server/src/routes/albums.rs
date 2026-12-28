use crate::error::{ApiJson, AppError};
use crate::extractors::{AuthSession, RbacContext};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use truongphoto_core::{AlbumSharePermission, AlbumShareView, AlbumSortOrder, AlbumSummary};
use truongphoto_db::{repo, DbError};

fn ensure_contributor(rbac: &RbacContext) -> Result<(), AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required.",
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct AlbumListResponse {
    pub items: Vec<AlbumSummary>,
}

#[derive(Debug, Serialize)]
pub struct AlbumResponse {
    pub album: AlbumSummary,
}

#[derive(Debug, Deserialize)]
pub struct CreateAlbumRequest {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub asset_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAlbumRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub cover_asset_id: Option<String>,
    #[serde(default)]
    pub sort_order: Option<AlbumSortOrder>,
}

#[derive(Debug, Deserialize)]
pub struct AlbumAssetsRequest {
    pub asset_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct AddedCountResponse {
    pub added_count: usize,
}

#[derive(Debug, Serialize)]
pub struct RemovedCountResponse {
    pub removed_count: usize,
}

#[derive(Debug, Deserialize)]
pub struct ShareInput {
    pub user_id: String,
    pub permission: AlbumSharePermission,
}

#[derive(Debug, Deserialize)]
pub struct ReplaceSharesRequest {
    pub shares: Vec<ShareInput>,
}

#[derive(Debug, Serialize)]
pub struct SharesResponse {
    pub shares: Vec<AlbumShareView>,
}

#[derive(Deserialize, Default)]
pub struct AlbumListQuery {
    #[serde(default)]
    writable: bool,
}

/// `GET /api/albums` (Authenticated + RbacContext).
pub async fn list_albums(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<AlbumListQuery>,
) -> Result<axum::response::Response, AppError> {
    if query.writable {
        ensure_contributor(&rbac)?;
    }
    // Counting every album's photos takes a while with thousands of albums: a client that
    // already has the current list gets `304 Not Modified`.
    let etag = super::etag::library_etag(
        &rbac,
        "albums",
        if query.writable { "writable" } else { "" },
        state.db.write_generation(),
    );
    if super::etag::is_fresh(&headers, &etag) {
        return Ok(super::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let user_id = rbac.auth.user.id;
    let items = state
        .db
        .read(move |conn| {
            repo::albums::list_albums_filtered(conn, &user_id, &scope, query.writable)
        })
        .await?;
    Ok(super::etag::tagged_json(AlbumListResponse { items }, &etag))
}

/// `POST /api/albums` (RequireContributor).
pub async fn create_album(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateAlbumRequest>,
) -> Result<(StatusCode, Json<AlbumResponse>), AppError> {
    ensure_contributor(&rbac)?;
    let title = req.title.trim().to_string();
    if title.is_empty() || title.len() > 200 {
        return Err(AppError::validation(
            "Album title must be 1..=200 characters.",
        ));
    }

    let owner_id = rbac.auth.user.id;
    let scope = rbac.scope;
    let album = state
        .db
        .write(move |conn| {
            repo::albums::create_album(
                conn,
                &owner_id,
                &title,
                req.description.as_deref(),
                &req.asset_ids,
                &scope,
            )
        })
        .await?;

    Ok((StatusCode::CREATED, Json(AlbumResponse { album })))
}

#[derive(Deserialize, Default)]
pub struct AlbumDetailQuery {
    #[serde(default)]
    compact: bool,
}

/// `GET /api/albums/{id}` (Authenticated + album access + RbacContext).
pub async fn get_album(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    Query(query): Query<AlbumDetailQuery>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, AppError> {
    if query.compact {
        let etag =
            super::etag::library_etag(&rbac, "album-grid", &album_id, state.db.write_generation());
        if super::etag::is_fresh(&headers, &etag) {
            return Ok(super::etag::not_modified(&etag));
        }
        let user_id = rbac.auth.user.id;
        let role = rbac.auth.user.role;
        let scope = rbac.scope;
        let grid = state
            .db
            .read(move |conn| repo::albums::get_album_grid(conn, &album_id, &user_id, role, &scope))
            .await?
            .ok_or_else(|| AppError::not_found("Album not found."))?;
        return Ok(super::etag::tagged_json(grid, &etag));
    }
    let user_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let scope = rbac.scope;
    let detail = state
        .db
        .read(move |conn| repo::albums::get_album_detail(conn, &album_id, &user_id, role, &scope))
        .await?
        .ok_or_else(|| AppError::not_found("Album not found."))?;
    Ok(Json(detail).into_response())
}

/// `PATCH /api/albums/{id}` (Album Owner or Admin, Contributor+ role required).
pub async fn update_album(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdateAlbumRequest>,
) -> Result<Json<AlbumResponse>, AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required to edit albums.",
        ));
    }
    if let Some(ref raw_title) = req.title {
        let trimmed = raw_title.trim();
        if trimmed.is_empty() || trimmed.len() > 200 {
            return Err(AppError::validation(
                "Album title must be 1..=200 characters.",
            ));
        }
    }
    let user_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let scope = rbac.scope;
    let album = state
        .db
        .write(move |conn| {
            let perm = repo::albums::get_user_album_permission(conn, &album_id, &user_id, role)?
                .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            if !perm.can_manage() {
                return Err(DbError::InvalidArgument("__FORBIDDEN__".to_string()));
            }
            let updated = repo::albums::update_album(
                conn,
                &album_id,
                req.title.as_deref(),
                req.description.as_deref(),
                req.cover_asset_id.as_deref(),
                req.sort_order,
                &scope,
            )?
            .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            Ok(updated)
        })
        .await
        .map_err(|e| match e {
            DbError::InvalidArgument(ref m) if m == "__FORBIDDEN__" => {
                AppError::forbidden("Only the album owner or an administrator may edit this album.")
            }
            other => AppError::from(other),
        })?;

    Ok(Json(AlbumResponse { album }))
}

/// `DELETE /api/albums/{id}` (Album Owner or Admin, Contributor+ role required).
pub async fn delete_album(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    if !auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required to delete albums.",
        ));
    }
    let user_id = auth.user.id;
    let role = auth.user.role;
    state
        .db
        .write(move |conn| {
            let perm = repo::albums::get_user_album_permission(conn, &album_id, &user_id, role)?
                .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            if !perm.can_manage() {
                return Err(DbError::InvalidArgument("__FORBIDDEN__".to_string()));
            }
            let deleted = repo::albums::delete_album(conn, &album_id)?;
            if !deleted {
                return Err(DbError::NotFound("Album not found.".to_string()));
            }
            Ok(())
        })
        .await
        .map_err(|e| match e {
            DbError::InvalidArgument(ref m) if m == "__FORBIDDEN__" => AppError::forbidden(
                "Only the album owner or an administrator may delete this album.",
            ),
            other => AppError::from(other),
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/albums/{id}/assets` (Owner, Admin, or `contribute` share + folder ACL + Contributor role).
pub async fn add_album_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    ApiJson(req): ApiJson<AlbumAssetsRequest>,
) -> Result<Json<AddedCountResponse>, AppError> {
    ensure_contributor(&rbac)?;
    if req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 2000 items per request.",
        ));
    }
    let user_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let scope = rbac.scope;
    let added_count = state
        .db
        .write(move |conn| {
            let perm = repo::albums::get_user_album_permission(conn, &album_id, &user_id, role)?
                .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            if !perm.can_contribute() {
                return Err(DbError::InvalidArgument("__FORBIDDEN__".to_string()));
            }
            repo::albums::add_album_assets(conn, &album_id, &user_id, &req.asset_ids, &scope)
        })
        .await
        .map_err(|e| match e {
            DbError::InvalidArgument(ref m) if m == "__FORBIDDEN__" => {
                AppError::forbidden("You do not have permission to add assets to this album.")
            }
            other => AppError::from(other),
        })?;

    Ok(Json(AddedCountResponse { added_count }))
}

/// `DELETE /api/albums/{id}/assets` (Owner, Admin, or `contribute` share + Contributor role).
pub async fn remove_album_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    ApiJson(req): ApiJson<AlbumAssetsRequest>,
) -> Result<Json<RemovedCountResponse>, AppError> {
    ensure_contributor(&rbac)?;
    if req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 2000 items per request.",
        ));
    }
    let user_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let scope = rbac.scope;
    let removed_count = state
        .db
        .write(move |conn| {
            let perm = repo::albums::get_user_album_permission(conn, &album_id, &user_id, role)?
                .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            if !perm.can_contribute() {
                return Err(DbError::InvalidArgument("__FORBIDDEN__".to_string()));
            }
            repo::albums::remove_album_assets(conn, &album_id, &req.asset_ids, &scope)
        })
        .await
        .map_err(|e| match e {
            DbError::InvalidArgument(ref m) if m == "__FORBIDDEN__" => {
                AppError::forbidden("You do not have permission to remove assets from this album.")
            }
            other => AppError::from(other),
        })?;

    Ok(Json(RemovedCountResponse { removed_count }))
}

/// `PUT /api/albums/{id}/shares` (Album Owner or Admin, Contributor+ role required).
pub async fn replace_album_shares(
    auth: AuthSession,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    ApiJson(req): ApiJson<ReplaceSharesRequest>,
) -> Result<Json<SharesResponse>, AppError> {
    if !auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required to manage album shares.",
        ));
    }
    if req.shares.len() > 500 {
        return Err(AppError::validation(
            "shares cannot exceed 500 entries per album.",
        ));
    }
    let user_id = auth.user.id;
    let role = auth.user.role;
    let pairs: Vec<(String, AlbumSharePermission)> = req
        .shares
        .into_iter()
        .map(|s| (s.user_id, s.permission))
        .collect();

    let shares = state
        .db
        .write(move |conn| {
            let perm = repo::albums::get_user_album_permission(conn, &album_id, &user_id, role)?
                .ok_or_else(|| DbError::NotFound("Album not found.".to_string()))?;
            if !perm.can_manage() {
                return Err(DbError::InvalidArgument("__FORBIDDEN__".to_string()));
            }
            repo::albums::replace_album_shares(conn, &album_id, &user_id, &pairs)
        })
        .await
        .map_err(|e| match e {
            DbError::InvalidArgument(ref m) if m == "__FORBIDDEN__" => {
                AppError::forbidden("Only the album owner or an administrator may manage shares.")
            }
            other => AppError::from(other),
        })?;

    Ok(Json(SharesResponse { shares }))
}
