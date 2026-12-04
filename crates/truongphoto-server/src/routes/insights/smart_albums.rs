//! Smart albums: saved searches shown as albums.

use crate::error::{ApiJson, AppError};
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use std::sync::Arc;
use truongphoto_core::{
    CreateSmartAlbumRequest, SearchRequest, SmartAlbumView, SmartAlbumsResponse,
};
use truongphoto_db::repo;

fn smart_album_view(row: repo::insights::SmartAlbumRow) -> Option<SmartAlbumView> {
    let request: SearchRequest = serde_json::from_str(&row.request_json).ok()?;
    Some(SmartAlbumView {
        id: row.id,
        title: row.title,
        request,
        created_at_ms: row.created_at_ms,
    })
}

/// `GET /api/smart-albums` (Authenticated): the user's saved searches.
pub async fn list_smart_albums(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<SmartAlbumsResponse>, AppError> {
    let user_id = rbac.auth.user.id;
    let rows = state
        .db
        .read(move |conn| repo::insights::list_smart_albums(conn, &user_id))
        .await?;
    Ok(Json(SmartAlbumsResponse {
        items: rows.into_iter().filter_map(smart_album_view).collect(),
    }))
}

/// `POST /api/smart-albums` (Authenticated): saves a search as a smart album.
pub async fn create_smart_album(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<CreateSmartAlbumRequest>,
) -> Result<Json<SmartAlbumView>, AppError> {
    let title = req.title.trim().to_string();
    if title.is_empty() || title.len() > 200 {
        return Err(AppError::validation("Title must be 1 to 200 characters."));
    }
    let mut request = req.request;
    // Paging belongs to whoever opens the album, not to the saved search.
    request.offset = Some(0);
    let request_json = serde_json::to_string(&request)
        .map_err(|e| AppError::internal(format!("Could not save search: {e}")))?;
    let user_id = rbac.auth.user.id;
    let now_ms = Utc::now().timestamp_millis();
    let row = state
        .db
        .write(move |conn| {
            repo::insights::create_smart_album(conn, &user_id, &title, &request_json, now_ms)
        })
        .await?;
    smart_album_view(row)
        .map(Json)
        .ok_or_else(|| AppError::internal("Saved search could not be read back."))
}

/// `DELETE /api/smart-albums/{id}` (owner).
pub async fn delete_smart_album(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    let user_id = rbac.auth.user.id;
    let deleted = state
        .db
        .write(move |conn| repo::insights::delete_smart_album(conn, &user_id, &id))
        .await?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found("Smart album not found."))
    }
}
