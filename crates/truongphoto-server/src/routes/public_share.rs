//! Read-only album links: owners create a link, and anyone on the network who has it can view
//! that album's photos (thumbnails and previews only) without an account. Nothing else in the
//! library is reachable through a link, and stopping the link revokes access immediately.

use crate::auth::generate_random_token;
use crate::error::ApiJson;
use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::routes::media::{original_response, preview_response, thumb_response, OriginalQuery};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    Json,
};
use chrono::Utc;
use std::sync::Arc;
use truongphoto_core::{
    AlbumLinkResponse, AlbumPermission, AssetKind, PublicAlbumItem, PublicAlbumResponse, RbacScope,
    UpdateAlbumLinkRequest,
};
use truongphoto_db::repo;

/// Only the album owner or an administrator may create, view or stop its link.
async fn ensure_can_share(
    state: &AppState,
    rbac: &RbacContext,
    album_id: &str,
) -> Result<(), AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Only contributors and administrators can share albums by link.",
        ));
    }
    let aid = album_id.to_string();
    let user_id = rbac.auth.user.id.clone();
    let role = rbac.auth.user.role;
    let permission = state
        .db
        .read(move |conn| repo::albums::get_user_album_permission(conn, &aid, &user_id, role))
        .await?
        .ok_or_else(|| AppError::not_found("Album not found."))?;
    if matches!(permission, AlbumPermission::Owner | AlbumPermission::Admin) {
        Ok(())
    } else {
        Err(AppError::forbidden(
            "Only the album owner or an administrator can share it by link.",
        ))
    }
}

fn link_response(state: &AppState, row: Option<repo::albums::AlbumLinkRow>) -> AlbumLinkResponse {
    let lan_urls = crate::routes::health::collect_lan_urls(state);
    match row {
        Some(row) => AlbumLinkResponse {
            token: Some(row.token),
            expires_at_ms: row.expires_at_ms,
            allow_download: row.allow_download,
            lan_urls,
        },
        None => AlbumLinkResponse {
            lan_urls,
            ..AlbumLinkResponse::default()
        },
    }
}

/// `GET /api/albums/{id}/link` (album owner or admin).
pub async fn get_album_link(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
) -> Result<Json<AlbumLinkResponse>, AppError> {
    ensure_can_share(&state, &rbac, &album_id).await?;
    let row = state
        .db
        .read(move |conn| repo::albums::get_album_public_link(conn, &album_id))
        .await?;
    Ok(Json(link_response(&state, row)))
}

/// `POST /api/albums/{id}/link` (album owner or admin): creates the link if needed.
pub async fn create_album_link(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
) -> Result<Json<AlbumLinkResponse>, AppError> {
    ensure_can_share(&state, &rbac, &album_id).await?;
    let candidate = generate_random_token()?;
    let user_id = rbac.auth.user.id.clone();
    let now_ms = Utc::now().timestamp_millis();
    let row = state
        .db
        .write(move |conn| {
            repo::albums::ensure_album_public_link(conn, &album_id, &candidate, &user_id, now_ms)
        })
        .await?;
    Ok(Json(link_response(&state, Some(row))))
}

/// `PATCH /api/albums/{id}/link` (album owner or admin): expiry and download permission.
pub async fn update_album_link(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdateAlbumLinkRequest>,
) -> Result<Json<AlbumLinkResponse>, AppError> {
    ensure_can_share(&state, &rbac, &album_id).await?;
    let row = state
        .db
        .write(move |conn| {
            repo::albums::update_album_public_link(
                conn,
                &album_id,
                req.expires_at_ms,
                req.allow_download,
            )
        })
        .await?
        .ok_or_else(|| AppError::not_found("This album is not shared by link."))?;
    Ok(Json(link_response(&state, Some(row))))
}

/// `DELETE /api/albums/{id}/link` (album owner or admin): stops the link.
pub async fn delete_album_link(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    ensure_can_share(&state, &rbac, &album_id).await?;
    state
        .db
        .write(move |conn| repo::albums::delete_album_public_link(conn, &album_id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Rejects anything that cannot be a token from [`generate_random_token`] before touching the
/// database (43 base64url characters).
fn plausible_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn link_not_found() -> AppError {
    AppError::not_found("This shared album link is no longer available.")
}

/// `GET /api/public/albums/{token}` (no account): the shared album's photo list.
pub async fn get_public_album(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
) -> Result<Json<PublicAlbumResponse>, AppError> {
    if !plausible_token(&token) {
        return Err(link_not_found());
    }
    let now_ms = Utc::now().timestamp_millis();
    let album = state
        .db
        .read(move |conn| repo::albums::get_public_album(conn, &token, now_ms))
        .await?
        .ok_or_else(link_not_found)?;
    let items = album
        .items
        .into_iter()
        .map(
            |(id, kind, aspect_ratio, capture_at_ms, duration_ms)| PublicAlbumItem {
                id,
                kind: kind.parse::<AssetKind>().unwrap_or(AssetKind::Photo),
                aspect_ratio,
                capture_at_ms,
                duration_ms,
            },
        )
        .collect();
    Ok(Json(PublicAlbumResponse {
        title: album.title,
        description: album.description,
        allow_download: album.allow_download,
        items,
    }))
}

/// Returns `(allow_download, is_video)` when `asset_id` belongs to the unexpired link `token`.
async fn public_item(
    state: &AppState,
    token: &str,
    asset_id: &str,
) -> Result<(bool, bool), AppError> {
    if !plausible_token(token) {
        return Err(link_not_found());
    }
    let (t, a) = (token.to_string(), asset_id.to_string());
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .read(move |conn| repo::albums::public_album_item(conn, &t, &a, now_ms))
        .await?
        .map(|(allow_download, kind)| (allow_download, kind == "video"))
        .ok_or_else(link_not_found)
}

/// `GET /api/public/albums/{token}/thumb/{asset_id}` (no account).
pub async fn get_public_thumb(
    State(state): State<Arc<AppState>>,
    AxumPath((token, asset_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    public_item(&state, &token, &asset_id).await?;
    thumb_response(state, RbacScope::AdminAll, false, asset_id, None, headers).await
}

/// `GET /api/public/albums/{token}/preview/{asset_id}` (no account).
pub async fn get_public_preview(
    State(state): State<Arc<AppState>>,
    AxumPath((token, asset_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    public_item(&state, &token, &asset_id).await?;
    preview_response(
        state,
        RbacScope::AdminAll,
        false,
        asset_id,
        crate::routes::media::PREVIEW_EDGE,
        false,
        headers,
    )
    .await
}

/// Query string for the guest original endpoint.
#[derive(Debug, serde::Deserialize, Default)]
#[serde(default)]
pub struct PublicOriginalQuery {
    pub download: Option<String>,
}

/// `GET /api/public/albums/{token}/original/{asset_id}[?download=1]` (no account): plays videos
/// in the page, and downloads originals only when the owner allowed downloads.
pub async fn get_public_original(
    State(state): State<Arc<AppState>>,
    AxumPath((token, asset_id)): AxumPath<(String, String)>,
    Query(q): Query<PublicOriginalQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let (allow_download, is_video) = public_item(&state, &token, &asset_id).await?;
    let wants_download = matches!(q.download.as_deref(), Some("1") | Some("true"));
    if (wants_download || !is_video) && !allow_download {
        return Err(AppError::forbidden(
            "The album owner has not allowed downloads from this link.",
        ));
    }
    let query = OriginalQuery {
        retry: 0,
        file_role: None,
        mode: None,
        download: wants_download.then(|| "1".to_string()),
    };
    original_response(state, RbacScope::AdminAll, false, asset_id, query, headers).await
}

#[cfg(test)]
mod tests {
    use super::plausible_token;

    #[test]
    fn only_well_formed_tokens_reach_the_database() {
        assert!(plausible_token(&"a".repeat(43)));
        assert!(plausible_token(
            "AbC-_0123456789abcdefghijklmnopqrstuvwxyzAB"
        ));
        assert!(!plausible_token(&"a".repeat(42)));
        assert!(!plausible_token(
            "../../../../etc/passwd/../../../../../../../"
        ));
        assert!(!plausible_token(&format!("{}%", "a".repeat(42))));
    }
}
