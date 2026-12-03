//! Read-only album links: owners create a link, and anyone on the network who has it can view
//! that album's photos (thumbnails and previews only) without an account. Nothing else in the
//! library is reachable through a link, and stopping the link revokes access immediately.

use crate::auth::generate_random_token;
use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::routes::media::{preview_response, thumb_response};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    Json,
};
use chrono::Utc;
use std::sync::Arc;
use truongphoto_core::{
    AlbumLinkResponse, AlbumPermission, AssetKind, PublicAlbumItem, PublicAlbumResponse, RbacScope,
};
use truongphoto_db::repo;

/// Only the album owner or an administrator may create, view or stop its link.
async fn ensure_can_share(
    state: &AppState,
    rbac: &RbacContext,
    album_id: &str,
) -> Result<(), AppError> {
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

/// `GET /api/albums/{id}/link` (album owner or admin).
pub async fn get_album_link(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(album_id): AxumPath<String>,
) -> Result<Json<AlbumLinkResponse>, AppError> {
    ensure_can_share(&state, &rbac, &album_id).await?;
    let token = state
        .db
        .read(move |conn| repo::albums::get_album_public_link(conn, &album_id))
        .await?;
    Ok(Json(AlbumLinkResponse { token }))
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
    let token = state
        .db
        .write(move |conn| {
            repo::albums::ensure_album_public_link(conn, &album_id, &candidate, &user_id, now_ms)
        })
        .await?;
    Ok(Json(AlbumLinkResponse { token: Some(token) }))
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
    let album = state
        .db
        .read(move |conn| repo::albums::get_public_album(conn, &token))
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
        items,
    }))
}

async fn ensure_in_public_album(
    state: &AppState,
    token: &str,
    asset_id: &str,
) -> Result<(), AppError> {
    if !plausible_token(token) {
        return Err(link_not_found());
    }
    let (t, a) = (token.to_string(), asset_id.to_string());
    let ok = state
        .db
        .read(move |conn| repo::albums::public_album_contains(conn, &t, &a))
        .await?;
    if ok {
        Ok(())
    } else {
        Err(link_not_found())
    }
}

/// `GET /api/public/albums/{token}/thumb/{asset_id}` (no account).
pub async fn get_public_thumb(
    State(state): State<Arc<AppState>>,
    AxumPath((token, asset_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    ensure_in_public_album(&state, &token, &asset_id).await?;
    thumb_response(state, RbacScope::AdminAll, false, asset_id, false, headers).await
}

/// `GET /api/public/albums/{token}/preview/{asset_id}` (no account).
pub async fn get_public_preview(
    State(state): State<Arc<AppState>>,
    AxumPath((token, asset_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    ensure_in_public_album(&state, &token, &asset_id).await?;
    preview_response(state, RbacScope::AdminAll, false, asset_id, headers).await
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
