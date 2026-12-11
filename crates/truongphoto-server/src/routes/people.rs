use crate::ai::worker::run_face_clustering;
use crate::error::{ApiJson, AppError};
use crate::extractors::{RbacContext, RequireAdmin};
use crate::routes::library::AssetListResponse;
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        StatusCode,
    },
    response::Response,
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use truongphoto_ai::{
    crop_face_thumbnail_webp, encode_centroid_le, l2_normalize, HybridVectorIndex,
    MIN_SEED_FACE_QUALITY,
};
use truongphoto_core::{
    ClusterFacesResponse, MergePeopleRequest, MergePeopleResponse, PersonSummary,
    ReassignFaceRequest, ReassignFaceResponse, UpdatePersonRequest,
};
use truongphoto_db::{repo, rusqlite::Connection, DbError};
use truongphoto_media::decode::decode_image_to_srgb;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ListPeopleQuery {
    pub include_hidden: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct PersonListResponse {
    pub items: Vec<PersonSummary>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct PersonAssetsQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

fn atomic_write_bytes_sync(dest: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    truongphoto_core::process::atomic_write_bytes(dest, bytes)
}

pub(crate) fn recompute_person_centroid(
    conn: &Connection,
    faces_index: &HybridVectorIndex,
    person_id: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    let faces = repo::people::list_face_vector_ids_with_quality_for_person(conn, person_id)?;
    let face_count = faces.len();
    // Like new photos, side profiles and blurry faces don't shape the average face (it would
    // drift and miss later photos), unless the person has no better faces. Faces from before
    // quality scoring count as good.
    let (mut good, mut good_count) = (Vec::<f32>::new(), 0u64);
    let (mut all, mut all_count) = (Vec::<f32>::new(), 0u64);
    for (vid, quality) in faces {
        if let Some(vec) = faces_index.flat().get_f32(vid) {
            add_to_sum(&mut all, &vec);
            all_count += 1;
            if quality.is_none_or(|q| q >= MIN_SEED_FACE_QUALITY) {
                add_to_sum(&mut good, &vec);
                good_count += 1;
            }
        }
    }
    let (sum, count) = if good_count > 0 {
        (good, good_count)
    } else {
        (all, all_count)
    };

    match centroid_update(face_count, count) {
        CentroidUpdate::Remove => {
            repo::ai::delete_person_centroid(conn, person_id)?;
        }
        CentroidUpdate::Keep => {
            // The person still has faces but none of their embeddings could be read (for
            // example a damaged or partly copied face index): keep the existing average face
            // rather than deleting it, which would stop the person matching new photos.
            tracing::warn!(
                person_id,
                face_count,
                "face embeddings unavailable; keeping the existing average face"
            );
        }
        CentroidUpdate::Replace => {
            let centroid = l2_normalize(&sum);
            let blob = encode_centroid_le(&centroid);
            repo::ai::upsert_person_centroid(conn, person_id, count, &blob, now_ms)?;
        }
    }
    Ok(())
}

fn add_to_sum(sum: &mut Vec<f32>, vec: &[f32]) {
    if sum.is_empty() {
        *sum = vec![0.0; vec.len()];
    }
    for (acc, &v) in sum.iter_mut().zip(vec) {
        *acc += v;
    }
}

/// What to do with a person's stored average face after recomputing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CentroidUpdate {
    /// The person has no faces left.
    Remove,
    /// Faces exist but none of their embeddings could be read.
    Keep,
    /// At least one embedding was read.
    Replace,
}

fn centroid_update(face_count: usize, embeddings_read: u64) -> CentroidUpdate {
    if face_count == 0 {
        CentroidUpdate::Remove
    } else if embeddings_read == 0 {
        CentroidUpdate::Keep
    } else {
        CentroidUpdate::Replace
    }
}

/// `GET /api/people` (AuthSession + RbacContext; `?include_hidden=true|false`, Admin-only for hidden).
pub async fn list_people(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    Query(query): Query<ListPeopleQuery>,
) -> Result<axum::response::Response, AppError> {
    let etag = super::etag::library_etag(
        &state,
        &rbac,
        "people",
        raw_query.as_deref().unwrap_or(""),
        true,
    );
    if super::etag::is_fresh(&headers, &etag) {
        return Ok(super::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let include_hidden = query.include_hidden.unwrap_or(false) && rbac.auth.user.role.is_admin();
    let items = state
        .db
        .read(move |conn| repo::people::list_people_filtered(conn, &scope, include_hidden))
        .await?;
    Ok(super::etag::tagged_json(
        PersonListResponse { items },
        &etag,
    ))
}

/// `GET /api/people/{id}` (AuthSession + RbacContext; `404` if 0 active faces in allowed folders).
pub async fn get_person(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(person_id): AxumPath<String>,
) -> Result<Json<PersonSummary>, AppError> {
    let scope = rbac.scope;
    let is_admin = rbac.auth.user.role.is_admin();
    let person = state
        .db
        .read(move |conn| repo::people::get_person_by_id(conn, &scope, &person_id))
        .await?
        .filter(|p| is_admin || !p.is_hidden)
        .ok_or_else(|| AppError::not_found("Person not found."))?;

    Ok(Json(person))
}

/// `GET /api/people/{id}/assets` (AuthSession + RbacContext; `?cursor&limit`).
pub async fn list_person_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(person_id): AxumPath<String>,
    Query(query): Query<PersonAssetsQuery>,
) -> Result<Json<AssetListResponse>, AppError> {
    let scope = rbac.scope;
    let is_admin = rbac.auth.user.role.is_admin();
    let cursor = query.cursor;
    let limit = query.limit.unwrap_or(100);

    let (items, next_cursor, total_count) = state
        .db
        .read(move |conn| {
            let person = repo::people::get_person_by_id(conn, &scope, &person_id)?;
            let visible = person.filter(|p| is_admin || !p.is_hidden);
            if visible.is_none() {
                return Err(DbError::NotFound("Person not found.".to_string()));
            }
            repo::people::list_person_assets(conn, &scope, &person_id, cursor.as_deref(), limit)
        })
        .await?;

    Ok(Json(AssetListResponse {
        items,
        next_cursor,
        total_count,
    }))
}

/// `GET /api/media/faces/{face_id}/thumb` (AuthSession + RbacContext; `404` outside caller's `RbacScope`).
pub async fn get_face_thumb(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(face_id): AxumPath<String>,
) -> Result<Response, AppError> {
    let bytes = face_thumb_bytes(&state, rbac.scope, &face_id).await?;
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/webp")
        .header(CACHE_CONTROL, "private, max-age=86400")
        .body(Body::from(bytes))
        .map_err(|e| AppError::internal(format!("Failed to build face thumb response: {e}")))
}

/// A face crop is only taken from the cached viewer preview when the padded face spans at least
/// this many preview pixels (the crop is 160 px); smaller faces use the original.
const FACE_CROP_MIN_SOURCE_PX: f64 = 120.0;

/// The cached face crop of `face_id` visible within `scope`, generating it first if needed.
/// Crops come from the cached 2048 px viewer preview when it is sharp enough, so most avatars
/// never wait on decoding a full-size original from a slow disk.
pub(crate) async fn face_thumb_bytes(
    state: &AppState,
    scope: truongphoto_core::RbacScope,
    face_id: &str,
) -> Result<Vec<u8>, AppError> {
    let fid = face_id.to_string();
    let default_paths = state.default_paths.clone();

    let (src_opt, settings) = state
        .db
        .read(move |conn| {
            let src = repo::ai::get_face_with_asset_for_thumb(conn, &scope, &fid)?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((src, settings))
        })
        .await?;

    let src = src_opt.ok_or_else(|| AppError::not_found("Face not found."))?;
    let p0 = &face_id[..face_id.len().min(2)];
    let cache_dir = PathBuf::from(&settings.cache_dir);
    let cache_path = cache_dir
        .join("faces")
        .join(p0)
        .join(format!("{face_id}.webp"));

    if cache_path.is_file() {
        return tokio::fs::read(&cache_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to read cached face thumb: {e}")));
    }
    let lock_key = format!("face_thumb:{face_id}");
    let _guard = state.cache_mgr.singleflight_lock(&lock_key).await;
    if cache_path.is_file() {
        return tokio::fs::read(&cache_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to read cached face thumb: {e}")));
    }

    let preview_path = cache_dir
        .join("previews")
        .join(crate::routes::media::asset_prefix(&src.asset_id))
        .join(format!("{}.webp", src.asset_id));
    let img_path = crate::ingest::cache_mgr::safe_join_no_symlinks(
        Path::new(&src.folder_root_path),
        &src.primary_rel_path,
    )
    .ok_or_else(|| AppError::not_found("Invalid media file path."))?;

    let bbox = (src.bbox_x, src.bbox_y, src.bbox_w, src.bbox_h);
    let dest_clone = cache_path.clone();
    let _decode_permit = state.cache_mgr.acquire_image_decode_permit().await;
    tokio::task::spawn_blocking(move || {
        let from_preview = preview_path
            .is_file()
            .then(|| decode_image_to_srgb(&preview_path).ok())
            .flatten()
            .filter(|rgb| {
                let side = bbox.2.max(0.0) * f64::from(rgb.width());
                let side = side.max(bbox.3.max(0.0) * f64::from(rgb.height())) * 1.7;
                side >= FACE_CROP_MIN_SOURCE_PX
            });
        let rgb = match from_preview {
            Some(rgb) => rgb,
            None => {
                if !img_path.is_file() {
                    return Err(AppError::not_found("Media file does not exist on disk."));
                }
                decode_image_to_srgb(&img_path)
                    .map_err(|e| AppError::internal(format!("Failed to decode face source: {e}")))?
            }
        };
        let webp = crop_face_thumbnail_webp(&rgb, bbox)
            .map_err(|e| AppError::internal(format!("Failed to crop face thumb: {e}")))?;
        atomic_write_bytes_sync(&dest_clone, &webp)
            .map_err(|e| AppError::internal(format!("Failed to cache face thumb: {e}")))?;
        Ok::<Vec<u8>, AppError>(webp)
    })
    .await
    .map_err(|e| AppError::internal(format!("Face thumbnail worker panicked: {e}")))?
}

/// `PATCH /api/people/{id}` (RequireAdmin).
pub async fn update_person(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(person_id): AxumPath<String>,
    ApiJson(req): ApiJson<UpdatePersonRequest>,
) -> Result<Json<PersonSummary>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let updated = state
        .db
        .write(move |conn| repo::people::update_person(conn, &person_id, &req, now_ms))
        .await?
        .ok_or_else(|| AppError::not_found("Person not found."))?;
    // A rename can merge people and hiding takes a person out of matching.
    state.ai.people_changed();
    Ok(Json(updated))
}

/// `POST /api/people/merge` (RequireAdmin; merges faces and recomputes target centroid).
pub async fn merge_people(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<MergePeopleRequest>,
) -> Result<Json<MergePeopleResponse>, AppError> {
    if req.target_person_id.trim().is_empty() {
        return Err(AppError::validation("target_person_id must not be empty."));
    }

    let now_ms = Utc::now().timestamp_millis();
    let faces_idx = Arc::clone(state.ai.faces_index());
    let target_id = req.target_person_id.clone();
    let source_ids = req.source_person_ids;
    let respect_not_same = req.respect_not_same;

    let (person, merged_faces) = state
        .db
        .write(move |conn| {
            let Some((person, merged_faces)) = repo::people::merge_people(
                conn,
                &source_ids,
                &target_id,
                now_ms,
                respect_not_same,
            )?
            else {
                return Err(DbError::NotFound("Target person not found.".to_string()));
            };
            recompute_person_centroid(conn, &faces_idx, &target_id, now_ms)?;
            Ok((person, merged_faces))
        })
        .await?;
    state.ai.people_changed();

    Ok(Json(MergePeopleResponse {
        person,
        merged_faces,
    }))
}

/// `POST /api/people/{id}/faces/{face_id}/reassign` (RequireAdmin).
pub async fn reassign_face(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath((person_id, face_id)): AxumPath<(String, String)>,
    ApiJson(req): ApiJson<ReassignFaceRequest>,
) -> Result<Json<ReassignFaceResponse>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let faces_idx = Arc::clone(state.ai.faces_index());

    let res = state
        .db
        .write(move |conn| {
            let (res, old_person_id) = repo::people::reassign_face_returning_old(
                conn,
                &face_id,
                req.target_person_id.as_deref(),
                req.new_person_name.as_deref(),
                now_ms,
            )?
            .ok_or_else(|| DbError::NotFound("Face not found.".to_string()))?;

            if let Some(ref old_pid) = old_person_id {
                let _ = recompute_person_centroid(conn, &faces_idx, old_pid, now_ms);
            } else if !person_id.is_empty() && person_id != "unassigned" {
                let _ = recompute_person_centroid(conn, &faces_idx, &person_id, now_ms);
            }
            if let Some(ref new_pid) = res.person_id {
                if old_person_id.as_deref() != Some(new_pid.as_str()) {
                    let _ = recompute_person_centroid(conn, &faces_idx, new_pid, now_ms);
                    // Moving a face between people says they are different: automatic merging
                    // must never fold them back together.
                    if let Some(ref old_pid) = old_person_id {
                        repo::insights::dismiss_person_merge(conn, old_pid, new_pid, now_ms)?;
                    }
                }
            }
            Ok(res)
        })
        .await?;
    state.ai.people_changed();

    Ok(Json(res))
}

/// `POST /api/people/cluster` (RequireAdmin -> `202 Accepted` `ClusterFacesResponse`).
pub async fn cluster_people(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<ClusterFacesResponse>), AppError> {
    let _worker_guard = state.ai.worker_lock.lock().await;
    // Asked for by hand: look at every unassigned face again, not only new ones.
    state.ai.people_changed();
    let mut res = run_face_clustering(&state).await?;
    // Asked for by hand: merge waiting groups now rather than on the background schedule.
    res.people_merged += crate::ai::worker::maybe_auto_merge_people(&state, false, true).await;
    Ok((StatusCode::ACCEPTED, Json(res)))
}

#[cfg(test)]
mod centroid_tests {
    use super::{centroid_update, CentroidUpdate};

    #[test]
    fn unreadable_embeddings_never_delete_a_persons_average_face() {
        assert_eq!(centroid_update(0, 0), CentroidUpdate::Remove);
        assert_eq!(centroid_update(12, 0), CentroidUpdate::Keep);
        assert_eq!(centroid_update(12, 3), CentroidUpdate::Replace);
    }
}
