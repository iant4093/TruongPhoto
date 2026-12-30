use crate::error::{ApiJson, AppError};
use crate::extractors::{RbacContext, RequireAdmin, RequireContributor};
use crate::ingest::trash_gc::{purge_assets_inner, TrashReview};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use truongphoto_core::{
    AssetDetail, AssetSummary, CreateStackRequest, MediaTagView, PurgeReport, SetStackCoverRequest,
    ShareableUser, TimelineBucket, TimelinePlaceholdersResponse, UpdateOverridesRequest,
    WsServerEvent,
};
use truongphoto_db::{repo, DbError};

fn ensure_contributor(rbac: &RbacContext) -> Result<(), AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required.",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct AssetsQueryParams {
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub favorite: Option<bool>,
    #[serde(default)]
    pub before_ms: Option<i64>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub collapse_stacks: Option<bool>,
    /// Only photos with a face of this person (the person's page).
    #[serde(default)]
    pub person_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AssetBucketsQueryParams {
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub collapse_stacks: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct StackGroupResponse {
    pub stack_group_id: String,
}

#[derive(Debug, Serialize)]
pub struct RebuildStacksResponse {
    pub scanned_photos: usize,
    pub stacked_assets: usize,
    pub stack_groups: usize,
}

#[derive(Debug, Serialize)]
pub struct AssetListResponse {
    pub items: Vec<AssetSummary>,
    pub next_cursor: Option<String>,
    pub total_count: i64,
}

#[derive(Debug, Serialize)]
pub struct AssetBucketsResponse {
    pub buckets: Vec<TimelineBucket>,
}

#[derive(Debug, Serialize)]
pub struct TrashListResponse<T> {
    pub items: Vec<T>,
    pub total_count: i64,
}

#[derive(Debug, Deserialize)]
pub struct FavoriteRequest {
    pub is_favorite: bool,
}

#[derive(Debug, Deserialize)]
pub struct BatchFavoriteRequest {
    pub asset_ids: Vec<String>,
    pub is_favorite: bool,
}

#[derive(Debug, Serialize)]
pub struct BatchFavoriteResponse {
    pub asset_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct FavoriteResponse {
    pub id: String,
    pub is_favorite: bool,
}

#[derive(Debug, Deserialize)]
pub struct AddTagRequest {
    pub tag: String,
}

#[derive(Debug, Serialize)]
pub struct TagsResponse {
    pub tags: Vec<MediaTagView>,
}

#[derive(Debug, Deserialize)]
pub struct AssetIdsRequest {
    pub asset_ids: Vec<String>,
    #[serde(default)]
    pub undo_deleted_at_ms: Option<i64>,
    #[serde(default)]
    pub expected_deleted_at_ms: Option<std::collections::HashMap<String, i64>>,
}

#[derive(Debug, Deserialize)]
pub struct TrashAssetsRequest {
    pub asset_ids: Vec<String>,
    /// Also trash every other version stacked with these photos (a timeline tile stands for
    /// the whole stack). The viewer trashes single versions.
    #[serde(default)]
    pub whole_stacks: bool,
}

#[derive(Debug, Serialize)]
pub struct TrashedCountResponse {
    pub trashed_count: usize,
    pub trashed_ids: Vec<String>,
    pub deleted_at_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct RestoredCountResponse {
    pub restored_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct PurgeTrashRequest {
    pub asset_ids: Option<Vec<String>>,
    pub all: Option<bool>,
    pub expected: Option<std::collections::HashMap<String, TrashReview>>,
}

#[derive(Debug, Serialize)]
pub struct ShareableUsersResponse {
    pub items: Vec<ShareableUser>,
}

/// A person filter is only served for a person the caller may see (hidden people are
/// admin-only), like `GET /api/people/{id}/assets`.
async fn ensure_person_visible(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    person_id: Option<&str>,
) -> Result<(), AppError> {
    let Some(person_id) = person_id.map(str::to_owned) else {
        return Ok(());
    };
    let scope = rbac.scope.clone();
    let is_admin = rbac.auth.user.role.is_admin();
    state
        .db
        .read(move |conn| {
            let person = repo::people::get_person_by_id(conn, &scope, &person_id)?;
            if person.is_some_and(|p| is_admin || !p.is_hidden) {
                Ok(())
            } else {
                Err(DbError::NotFound("Person not found.".to_string()))
            }
        })
        .await?;
    Ok(())
}

/// `GET /api/assets` (Authenticated + RbacContext).
pub async fn list_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(params): Query<AssetsQueryParams>,
) -> Result<Json<AssetListResponse>, AppError> {
    ensure_person_visible(&state, &rbac, params.person_id.as_deref()).await?;
    let scope = rbac.scope;
    let query = repo::assets::AssetListQuery {
        folder_id: params.folder_id,
        path_prefix: params.path_prefix,
        favorite: params.favorite,
        before_ms: params.before_ms,
        cursor: params.cursor,
        limit: params.limit.unwrap_or(100),
        collapse_stacks: params.collapse_stacks.unwrap_or(true),
        person_id: params.person_id.clone(),
    };

    let (items, next_cursor, total_count) = state
        .db
        .read(move |conn| repo::assets::list_assets(conn, &scope, &query))
        .await?;

    Ok(Json(AssetListResponse {
        items,
        next_cursor,
        total_count,
    }))
}

/// Refresh saved results after a folder change without re-running a search,
/// fetching entire conversations or issuing a request for each thumbnail.
/// A visible photo with no ready preview has a null version. Omit photos
/// that are no longer visible to this user, just as when reopening a chat.
pub async fn thumbnail_versions(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<AssetIdsRequest>,
) -> Result<Json<std::collections::HashMap<String, Option<i64>>>, AppError> {
    if req.asset_ids.len() > 400 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 400 items per request.",
        ));
    }
    let scope = rbac.scope;
    let versions = state
        .db
        .read(move |conn| {
            let assets = repo::search::load_asset_summaries_by_ids(conn, &scope, &req.asset_ids)?;
            Ok(assets
                .into_iter()
                .map(|(id, asset)| (id, asset.thumb_v))
                .collect())
        })
        .await?;
    Ok(Json(versions))
}

/// `GET /api/assets/layout` (Authenticated + RbacContext): compact index of every timeline
/// tile for the same filters as `GET /api/assets` (cursor and limit are ignored).
pub async fn list_asset_layout(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    Query(params): Query<AssetsQueryParams>,
) -> Result<axum::response::Response, AppError> {
    let etag = super::etag::library_etag(
        &rbac,
        "layout",
        raw_query.as_deref().unwrap_or(""),
        // Faces are assigned to people by AI passes.
        state.db.layout_generation(params.person_id.is_some()),
    );
    ensure_person_visible(&state, &rbac, params.person_id.as_deref()).await?;
    if super::etag::is_fresh(&headers, &etag) {
        return Ok(super::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let query = repo::assets::AssetListQuery {
        folder_id: params.folder_id,
        path_prefix: params.path_prefix,
        favorite: params.favorite,
        before_ms: params.before_ms,
        cursor: None,
        limit: 0,
        collapse_stacks: params.collapse_stacks.unwrap_or(true),
        person_id: params.person_id.clone(),
    };
    let layout = state
        .db
        .read(move |conn| repo::assets::list_timeline_layout(conn, &scope, &query))
        .await?;
    Ok(super::etag::tagged_json(layout, &etag))
}

/// `GET /api/assets/layout/placeholders` (Authenticated + RbacContext): blurred previews for
/// the tiles of `GET /api/assets/layout` with the same filters, loaded after the layout itself.
pub async fn list_asset_layout_placeholders(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    Query(params): Query<AssetsQueryParams>,
) -> Result<axum::response::Response, AppError> {
    let etag = super::etag::library_etag(
        &rbac,
        "placeholders",
        raw_query.as_deref().unwrap_or(""),
        // Faces are assigned to people by AI passes.
        state.db.layout_generation(params.person_id.is_some()),
    );
    ensure_person_visible(&state, &rbac, params.person_id.as_deref()).await?;
    if super::etag::is_fresh(&headers, &etag) {
        return Ok(super::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let query = repo::assets::AssetListQuery {
        folder_id: params.folder_id,
        path_prefix: params.path_prefix,
        favorite: params.favorite,
        before_ms: params.before_ms,
        cursor: None,
        limit: 0,
        collapse_stacks: params.collapse_stacks.unwrap_or(true),
        person_id: params.person_id.clone(),
    };
    let (ids_fingerprint, hashes) = state
        .db
        .read(move |conn| repo::assets::list_timeline_placeholders(conn, &scope, &query))
        .await?;
    Ok(super::etag::tagged_json(
        TimelinePlaceholdersResponse {
            ids_fingerprint,
            hashes,
        },
        &etag,
    ))
}

/// `GET /api/assets/buckets` (Authenticated + RbacContext).
pub async fn list_asset_buckets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(params): Query<AssetBucketsQueryParams>,
) -> Result<Json<AssetBucketsResponse>, AppError> {
    let scope = rbac.scope;
    let folder_id = params.folder_id;
    let path_prefix = params.path_prefix;
    let collapse_stacks = params.collapse_stacks.unwrap_or(true);
    let buckets = state
        .db
        .read(move |conn| {
            repo::assets::list_timeline_buckets_filtered(
                conn,
                &scope,
                folder_id.as_deref(),
                path_prefix.as_deref(),
                collapse_stacks,
            )
        })
        .await?;
    Ok(Json(AssetBucketsResponse { buckets }))
}

/// `GET /api/assets/{id}` (Authenticated + RbacContext).
pub async fn get_asset_detail(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
) -> Result<Json<AssetDetail>, AppError> {
    let scope = rbac.scope;
    let user_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let detail = state
        .db
        .read(move |conn| {
            repo::assets::get_asset_detail_for_user(conn, &scope, &asset_id, Some((&user_id, role)))
        })
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;
    Ok(Json(with_histogram(&state, detail).await))
}

/// A regular scan skips files whose size and timestamp have not changed.
/// An admin may ask for one file to be checked without walking the library.
pub async fn refresh_file(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath((asset_id, file_id)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    use crate::ingest::scanner::{ingest_single_file, verify_volume_online, IngestOrigin};
    let (_, files, folder, _) = state
        .db
        .read(move |conn| {
            repo::assets::get_asset_with_files(
                conn,
                &truongphoto_core::RbacScope::AdminAll,
                &asset_id,
            )
        })
        .await?
        .ok_or_else(|| AppError::not_found("Photo not found."))?;
    let file = files
        .iter()
        .find(|f| f.id == file_id && f.folder_id == folder.id && !f.is_missing)
        .ok_or_else(|| {
            AppError::not_found("File not found. Check the original and rescan its folder.")
        })?;

    let lock = state.scanner.folder_lock(&folder.id);
    let _guard = lock
        .try_lock()
        .map_err(|_| AppError::conflict("A scan is in progress. Try again when it finishes."))?;
    if !matches!(verify_volume_online(&state, &folder).await, Ok(true)) {
        return Err(AppError::conflict(
            "Reconnect the original drive before refreshing this file.",
        ));
    }
    let root = folder.root_path.clone();
    let rel = file.rel_path.clone();
    let path = tokio::task::spawn_blocking(move || {
        crate::ingest::cache_mgr::safe_join_no_symlinks(Path::new(&root), &rel)
    })
    .await
    .map_err(|_| AppError::internal("Could not check the original file."))?
    .ok_or_else(|| {
        AppError::conflict(
            "The original file has moved or is unavailable. Check the folder and rescan.",
        )
    })?;
    let refreshed = ingest_single_file(&state,&folder,&path,IngestOrigin::Recheck(file))
        .await.map_err(|err| {
            tracing::warn!(file_id=%file.id,error=%err,"could not refresh saved original");
            AppError::conflict("Could not refresh this file. Check that the original opens and is no longer being edited.")
        })?
        .ok_or_else(|| AppError::conflict("The original has changed or is unavailable. Check the folder and rescan."))?;
    if refreshed.changed {
        let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
            folder_id: folder.id,
            action: "scanned".into(),
        });
    }
    Ok(Json(serde_json::json!({"changed":refreshed.changed})))
}

/// Fills in the detail panel's histogram from the asset's 400 px thumbnail (histograms are not
/// stored); left empty when there is no thumbnail yet.
async fn with_histogram(state: &Arc<AppState>, mut detail: AssetDetail) -> AssetDetail {
    if detail.histogram.is_some() || !detail.summary.thumb_ready {
        return detail;
    }
    let Some(rel) = detail.summary.thumb_rel_path.clone() else {
        return detail;
    };
    let default_paths = state.default_paths.clone();
    let Ok(settings) = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await
    else {
        return detail;
    };
    let thumbs_dir = std::path::PathBuf::from(settings.thumbnails_dir);
    detail.histogram = tokio::task::spawn_blocking(move || {
        crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, &rel)
            .and_then(|path| truongphoto_media::histogram_from_file(&path))
    })
    .await
    .ok()
    .flatten();
    detail
}

/// `PATCH /api/assets/{id}/favorite` (RequireContributor + folder ACL).
pub async fn set_favorite(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    ApiJson(req): ApiJson<FavoriteRequest>,
) -> Result<Json<FavoriteResponse>, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    let aid = asset_id.clone();
    let is_favorite = state
        .db
        .write(move |conn| repo::assets::set_asset_favorite(conn, &scope, &aid, req.is_favorite))
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;

    let _ = state.ws_tx.send(WsServerEvent::FavoritesChanged {
        asset_ids: vec![asset_id.clone()],
        is_favorite,
    });
    Ok(Json(FavoriteResponse {
        id: asset_id,
        is_favorite,
    }))
}

/// `PATCH /api/assets/favorites`, with the same access rules as a single favourite.
pub async fn set_favorites(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<BatchFavoriteRequest>,
) -> Result<Json<BatchFavoriteResponse>, AppError> {
    ensure_contributor(&rbac)?;
    if req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 2000 items per request.",
        ));
    }
    let scope = rbac.scope;
    let asset_ids = state
        .db
        .write(move |conn| {
            repo::assets::set_assets_favorite(conn, &scope, &req.asset_ids, req.is_favorite)
        })
        .await?;
    if !asset_ids.is_empty() {
        let _ = state.ws_tx.send(WsServerEvent::FavoritesChanged {
            asset_ids: asset_ids.clone(),
            is_favorite: req.is_favorite,
        });
    }
    Ok(Json(BatchFavoriteResponse { asset_ids }))
}

/// `PATCH /api/assets/{id}/overrides` (RequireContributor + folder ACL; DB-only, never writes XMP).
pub async fn update_overrides(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdateOverridesRequest>,
) -> Result<Json<AssetDetail>, AppError> {
    ensure_contributor(&rbac)?;
    if let Some(rating) = req.rating {
        if rating > 5 {
            return Err(AppError::validation("rating must be between 0 and 5."));
        }
    }
    if req.gps_lat.is_some() != req.gps_lon.is_some() {
        return Err(AppError::validation(
            "gps_lat and gps_lon must both be provided together.",
        ));
    }
    if let Some(lat) = req.gps_lat {
        if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
            return Err(AppError::validation(
                "gps_lat must be a finite number between -90 and 90.",
            ));
        }
    }
    if let Some(lon) = req.gps_lon {
        if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
            return Err(AppError::validation(
                "gps_lon must be a finite number between -180 and 180.",
            ));
        }
    }

    let scope = rbac.scope;
    let actor_id = rbac.auth.user.id;
    let role = rbac.auth.user.role;
    let detail = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let updated =
                repo::assets::upsert_user_overrides(&tx, &scope, &asset_id, &actor_id, &req)?;
            if updated.is_none() {
                return Err(DbError::NotFound("Asset not found.".to_string()));
            }
            let detail = repo::assets::get_asset_detail_for_user(
                &tx,
                &scope,
                &asset_id,
                Some((&actor_id, role)),
            )?
            .ok_or_else(|| DbError::NotFound("Asset not found.".to_string()))?;
            tx.commit()?;
            Ok(detail)
        })
        .await?;

    Ok(Json(with_histogram(&state, detail).await))
}

/// `POST /api/assets/{id}/tags` (RequireContributor + folder ACL).
pub async fn add_tag(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    ApiJson(req): ApiJson<AddTagRequest>,
) -> Result<(StatusCode, Json<TagsResponse>), AppError> {
    ensure_contributor(&rbac)?;
    let tag = req.tag.trim().to_string();
    if tag.is_empty() || tag.len() > 128 {
        return Err(AppError::validation("Tag must be 1..=128 characters."));
    }

    let scope = rbac.scope;
    let actor_id = rbac.auth.user.id;
    let tags = state
        .db
        .write(move |conn| repo::tags::add_user_tag(conn, &scope, &asset_id, &actor_id, &tag))
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;

    Ok((StatusCode::CREATED, Json(TagsResponse { tags })))
}

/// `DELETE /api/assets/{id}/tags/{tag}` (RequireContributor + folder ACL).
pub async fn remove_tag(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath((asset_id, tag)): AxumPath<(String, String)>,
) -> Result<Json<TagsResponse>, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    let tags = state
        .db
        .write(move |conn| repo::tags::remove_or_reject_tag(conn, &scope, &asset_id, &tag))
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;

    Ok(Json(TagsResponse { tags }))
}

/// `POST /api/assets/trash` (RequireContributor + folder ACL).
pub async fn trash_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<TrashAssetsRequest>,
) -> Result<Json<TrashedCountResponse>, AppError> {
    ensure_contributor(&rbac)?;
    if req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 2000 items per request.",
        ));
    }
    let scope = rbac.scope;
    let actor_id = rbac.auth.user.id;
    let now_ms = Utc::now().timestamp_millis();
    let trashed_ids = state
        .db
        .write(move |conn| {
            let ids = if req.whole_stacks {
                repo::stacks::with_stack_members(conn, &scope, &req.asset_ids)?
            } else {
                req.asset_ids
            };
            repo::assets::soft_delete_with_receipt(conn, &scope, &actor_id, &ids, now_ms)
        })
        .await?;
    if !trashed_ids.is_empty() {
        notify_trash_change(&state, "trashed");
    }

    Ok(Json(TrashedCountResponse {
        trashed_count: trashed_ids.len(),
        trashed_ids,
        deleted_at_ms: now_ms,
    }))
}

/// `POST /api/trash/restore` (RequireContributor + folder ACL).
pub async fn restore_trash(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<AssetIdsRequest>,
) -> Result<Json<RestoredCountResponse>, AppError> {
    ensure_contributor(&rbac)?;
    if req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids cannot exceed 2000 items per request.",
        ));
    }
    let scope = rbac.scope;
    let now_ms = Utc::now().timestamp_millis();
    let (restored_count,rescans) = state
        .db
        .write(move |conn| {
            let ids = if let Some(stamp) = req.undo_deleted_at_ms {
                // Undo cannot restore an older deletion, or a later one by another user.
                let mut stmt = conn.prepare(
                    "SELECT id FROM assets WHERE id IN (SELECT value FROM json_each(?1))
                     AND deleted_at_ms=?2 AND deleted_by=?3",
                )?;
                let rows = stmt.query_map(
                    truongphoto_db::rusqlite::params![serde_json::to_string(&req.asset_ids)?, stamp, rbac.auth.user.id],
                    |r| r.get(0),
                )?;
                rows.collect::<Result<Vec<String>, _>>()?
            } else if let Some(expected) = req.expected_deleted_at_ms {
                let mut stmt = conn.prepare(
                    "SELECT a.id FROM assets a JOIN json_each(?1) wanted ON a.id=wanted.key
                     WHERE a.id IN (SELECT value FROM json_each(?2)) AND a.deleted_at_ms=wanted.value",
                )?;
                let rows = stmt.query_map(
                    truongphoto_db::rusqlite::params![serde_json::to_string(&expected)?, serde_json::to_string(&req.asset_ids)?],
                    |r| r.get(0),
                )?;
                rows.collect::<Result<Vec<String>, _>>()?
            } else {
                req.asset_ids
            };
            repo::assets::restore_with_rescans(conn, &scope, &ids, now_ms)
        })
        .await?;
    if restored_count > 0 {
        notify_trash_change(&state, "restored");
        if !rescans.is_empty() {
            tokio::spawn(crate::ingest::scanner::refresh_restored_files(
                state, rescans,
            ));
        }
    }

    Ok(Json(RestoredCountResponse { restored_count }))
}

/// Tells every open app and phone to reload after photos moved into or out of Trash (the event
/// carries no photo data, so it goes to everyone).
fn notify_trash_change(state: &AppState, action: &str) {
    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id: "all".to_string(),
        action: action.to_string(),
    });
}

/// `POST /api/trash/purge` (RequireAdmin ONLY).
pub async fn purge_trash(
    RequireAdmin(auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<PurgeTrashRequest>,
) -> Result<Json<PurgeReport>, AppError> {
    if req.all == Some(true) && req.expected.is_some() {
        return Err(AppError::validation(
            "A reviewed purge requires explicit asset IDs.",
        ));
    }
    let target_ids: Option<Vec<String>> = if req.all == Some(true) {
        None
    } else if let Some(ids) = req.asset_ids {
        if ids.is_empty() {
            return Ok(Json(PurgeReport::default()));
        }
        if ids.len() > 2_000 {
            return Err(AppError::validation(
                "asset_ids cannot exceed 2000 items per request.",
            ));
        }
        Some(ids)
    } else {
        return Err(AppError::validation(
            "Provide non-empty asset_ids or set all=true.",
        ));
    };

    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    // Run to completion even if the browser goes away mid-way (closed tab, phone asleep): a
    // purge stopped between moving files and updating records would leave photos half-gone.
    // The audit entry is written in the same task, so it's kept even then.
    let guard = state.trash_lock.clone().try_lock_owned().map_err(|_| {
        AppError::conflict("Another Trash cleanup is in progress. Try again when it finishes.")
    })?;
    let purge_state = Arc::clone(&state);
    let actor_id = auth.user.id;
    let ip_addr = Some(auth.peer.ip_string());
    let report = tokio::spawn(async move {
        let _guard = guard;
        let report = purge_assets_inner(
            &purge_state.db,
            Path::new(&settings.thumbnails_dir),
            Path::new(&settings.cache_dir),
            &purge_state.cache_mgr,
            Some(&purge_state.ai),
            target_ids,
            req.expected,
        )
        .await?;
        let detail_json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string());
        let _ = purge_state
            .db
            .write(move |conn| {
                repo::settings::insert_audit_log(
                    conn,
                    &repo::settings::NewAuditLog {
                        actor_user_id: Some(&actor_id),
                        action: "trash.purge",
                        target_type: Some("trash"),
                        target_id: None,
                        detail_json: &detail_json,
                        ip_addr: ip_addr.as_deref(),
                    },
                )?;
                Ok(())
            })
            .await;
        if report.purged_count > 0
            || report.disk_deleted_files > 0
            || !report.partial_errors.is_empty()
        {
            notify_trash_change(&purge_state, "purged");
        }
        Ok::<_, AppError>(report)
    })
    .await
    .map_err(|e| AppError::internal(format!("Trash purge stopped: {e}")))??;

    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub struct TrashQuery {
    #[serde(default)]
    pub preview: bool,
}

/// `GET /api/trash` (Contributor or Admin + RbacContext).
pub async fn list_trash(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(query): Query<TrashQuery>,
) -> Result<Response, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    if query.preview {
        let items = state
            .db
            .read(move |conn| repo::assets::trash_previews(conn, &scope))
            .await?;
        return Ok(Json(TrashListResponse {
            total_count: items.len() as i64,
            items,
        })
        .into_response());
    }
    let (items, total_count) = state
        .db
        .read(move |conn| repo::assets::list_trash(conn, &scope))
        .await?;
    Ok(Json(TrashListResponse { items, total_count }).into_response())
}

/// `GET /api/users/shareable` (RequireContributor).
pub async fn list_shareable_users(
    RequireContributor(_auth): RequireContributor,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ShareableUsersResponse>, AppError> {
    let items = state.db.read(repo::albums::list_shareable_users).await?;
    Ok(Json(ShareableUsersResponse { items }))
}

/// `POST /api/stacks` (Contributor or Admin + RbacContext) — manually group 2+ assets into a stack.
pub async fn create_stack(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateStackRequest>,
) -> Result<Json<StackGroupResponse>, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    let stack_group_id = state
        .db
        .write(move |conn| {
            repo::stacks::create_manual_stack(
                conn,
                &scope,
                &req.asset_ids,
                req.cover_asset_id.as_deref(),
            )
        })
        .await?;
    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id: "all".to_string(),
        action: "stacks_updated".to_string(),
    });
    Ok(Json(StackGroupResponse { stack_group_id }))
}

/// `POST /api/stacks/{group_id}/cover` (Contributor or Admin + RbacContext).
pub async fn set_stack_cover(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(group_id): AxumPath<String>,
    ApiJson(req): ApiJson<SetStackCoverRequest>,
) -> Result<StatusCode, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    state
        .db
        .write(move |conn| repo::stacks::set_stack_cover(conn, &scope, &group_id, &req.asset_id))
        .await?;
    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id: "all".to_string(),
        action: "stacks_updated".to_string(),
    });
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/stacks/{group_id}/members/{asset_id}` (Contributor or Admin + RbacContext).
pub async fn remove_from_stack(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath((group_id, asset_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, AppError> {
    ensure_contributor(&rbac)?;
    let scope = rbac.scope;
    state
        .db
        .write(move |conn| repo::stacks::remove_from_stack(conn, &scope, &group_id, &asset_id))
        .await?;
    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id: "all".to_string(),
        action: "stacks_updated".to_string(),
    });
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/admin/stacks/rebuild` (RequireAdmin) — re-extracts sub-second EXIF/dHash and rebuilds auto stacks.
pub async fn rebuild_stacks(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<RebuildStacksResponse>, AppError> {
    let report = crate::ingest::scanner::backfill_exif_and_stacks(state, true)
        .await
        .map_err(AppError::internal)?;
    Ok(Json(RebuildStacksResponse {
        scanned_photos: report.scanned_photos,
        stacked_assets: report.stacked_assets,
        stack_groups: report.stack_groups,
    }))
}
