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
use truongphoto_db::repo::people_history::{self, Scope};
use truongphoto_db::{
    repo,
    rusqlite::{Connection, OptionalExtension},
    DbError,
};
use truongphoto_media::decode::decode_image_to_srgb;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ListPeopleQuery {
    pub include_hidden: Option<bool>,
    pub section: Option<String>,
    pub q: Option<String>,
    pub ids: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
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
    // Limit reads on the single writer even for a person in thousands of
    // photos. User-confirmed faces take precedence over automatic assignments.
    let mut query = conn.prepare_cached(&format!(
        "SELECT COALESCE(fe.vector_id,f.vector_id), COALESCE(f.quality,0.5), f.assigned_by='manual',
                {}
         FROM faces f JOIN assets a ON a.id=f.asset_id
         LEFT JOIN face_embeddings fe ON fe.face_id=f.id
         {}
         WHERE f.person_id=?1 AND f.ignored=0 AND a.deleted_at_ms IS NULL AND a.is_hidden=0
         ORDER BY (f.assigned_by='manual') DESC, f.quality DESC, f.id",
         repo::people::FACE_SOURCE_SQL,
         repo::people::FACE_SOURCE_JOINS
    ))?;
    let vids = query.query_map([person_id], |r| {
        Ok((
            r.get::<_, Option<u32>>(0)?,
            r.get::<_, f32>(1)?,
            r.get::<_, bool>(2)?,
            repo::people::FaceSighting::from_row(r, 3)?,
        ))
    })?;
    let candidates = vids.collect::<Result<Vec<_>, _>>()?;
    drop(query);
    let face_count = candidates.len();
    let valid: Vec<_> = candidates
        .into_iter()
        .filter(|(vid, quality, manual, ..)| {
            vid.is_some() && (*manual || *quality >= MIN_SEED_FACE_QUALITY)
        })
        .collect();
    let selected =
        repo::people::independent_sightings(valid.iter().map(|(_, _, _, source)| source));
    let mut samples = Vec::new();
    for rank in selected {
        let (Some(vid), quality, manual, ..) = valid[rank] else {
            continue;
        };
        if !faces_index.has_embedding(vid) {
            continue;
        }
        if let Some(vec) = faces_index.flat().get_f32(vid) {
            let weight = if manual { 1.0 } else { quality.clamp(0.3, 1.0) };
            samples.push((l2_normalize(&vec), weight, manual));
            if samples.len() >= 128 {
                break;
            }
        }
    }
    // Use a preliminary center to trim distant automatic outliers. Manual
    // assignments always participate. This never deletes a face or changes a label.
    let mut sum = vec![0.0; faces_index.flat().dim()];
    for (vec, weight, _) in &samples {
        for (acc, &v) in sum.iter_mut().zip(vec) {
            *acc += v * weight;
        }
    }
    let mut count = samples.len() as u64;
    if count >= 4 {
        let center = l2_normalize(&sum);
        for (vec, weight, manual) in &samples {
            if !manual && vec.iter().zip(&center).map(|(a, b)| a * b).sum::<f32>() < 0.35 {
                for (acc, &v) in sum.iter_mut().zip(vec) {
                    *acc -= v * weight;
                }
                count -= 1;
            }
        }
    }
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
        &rbac,
        "people",
        raw_query.as_deref().unwrap_or(""),
        state.db.people_generation(),
    );
    if super::etag::is_fresh(&headers, &etag) {
        return Ok(super::etag::not_modified(&etag));
    }
    let scope = rbac.scope;
    let include_hidden = query.include_hidden.unwrap_or(false) && rbac.auth.user.role.is_admin();
    if let Some(raw) = query.ids {
        let ids = raw
            .split(',')
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if ids.len() > 200 {
            return Err(AppError::validation("Select at most 200 profiles at once."));
        }
        let items = state
            .db
            .read(move |db| repo::people::summaries_by_id(db, &scope, &ids, include_hidden))
            .await?;
        return Ok(super::etag::tagged_json(
            PersonListResponse { items },
            &etag,
        ));
    }
    if query.section.is_some()
        || query.limit.is_some()
        || query.q.is_some()
        || query.cursor.is_some()
    {
        let mut section = query.section.unwrap_or_else(|| "all".into());
        if section == "exact" && include_hidden {
            section = "exact_all".into();
        }
        if matches!(section.as_str(), "hidden" | "exact_all") && !rbac.auth.user.role.is_admin() {
            return Err(AppError::forbidden(
                "Hidden profiles are available to administrators.",
            ));
        }
        let q = query.q.unwrap_or_default();
        if q.chars().count() > 256 {
            return Err(AppError::validation(
                "Search names using 256 characters or fewer.",
            ));
        }
        let after = query
            .cursor
            .map(|cursor| serde_json::from_str::<repo::people::PeopleAfter>(&cursor))
            .transpose()
            .map_err(|_| AppError::validation("Invalid People cursor."))?;
        let page = super::insights::ordered_people_page(
            &state,
            scope,
            section,
            q,
            query.limit.unwrap_or(100),
            after,
        )
        .await?;
        return Ok(super::etag::tagged_json(page, &etag));
    }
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

    if tokio::fs::metadata(&cache_path)
        .await
        .is_ok_and(|m| m.is_file())
    {
        return tokio::fs::read(&cache_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to read cached face thumb: {e}")));
    }
    let lock_key = format!("face_thumb:{face_id}");
    let guard = state.cache_mgr.singleflight_lock(&lock_key).await;
    if tokio::fs::metadata(&cache_path)
        .await
        .is_ok_and(|m| m.is_file())
    {
        return tokio::fs::read(&cache_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to read cached face thumb: {e}")));
    }

    let bbox = (src.bbox_x, src.bbox_y, src.bbox_w, src.bbox_h);
    let dest_clone = cache_path;
    let permit = state.cache_mgr.acquire_image_decode_permit().await;
    tokio::task::spawn_blocking(move || {
        // Dropping a pending HTTP response cannot stop a running image decoder.
        // Keep its slot and the per-face lock through the atomic cache write.
        let _held = (guard, permit);
        let rgb = face_crop_source(&src, &cache_dir)?;
        let webp = crop_face_thumbnail_webp(&rgb, bbox)
            .map_err(|e| AppError::internal(format!("Failed to crop face thumb: {e}")))?;
        atomic_write_bytes_sync(&dest_clone, &webp)
            .map_err(|e| AppError::internal(format!("Failed to cache face thumb: {e}")))?;
        Ok::<Vec<u8>, AppError>(webp)
    })
    .await
    .map_err(|e| AppError::internal(format!("Face thumbnail worker panicked: {e}")))?
}

/// Try the same revision of the viewer preview that the face detector used.
/// A tiny face needs the full original even at the maximum preview size.
fn face_crop_source(
    src: &repo::ai::FaceThumbSource,
    cache_dir: &Path,
) -> Result<image::RgbImage, AppError> {
    let padded_side = |width: u32, height: u32| {
        (src.bbox_w * f64::from(width)).max(src.bbox_h * f64::from(height)) * 1.7
    };
    let max_edge = crate::routes::media::PREVIEW_EDGE;
    if padded_side(max_edge, max_edge) >= FACE_CROP_MIN_SOURCE_PX {
        let preview = cache_dir
            .join("previews")
            .join(crate::routes::media::asset_prefix(&src.asset_id))
            .join(crate::routes::media::preview_name(
                &src.asset_id,
                src.media_revision,
            ));
        if let Ok(rgb) = decode_image_to_srgb(&preview) {
            if padded_side(rgb.width(), rgb.height()) >= FACE_CROP_MIN_SOURCE_PX {
                return Ok(rgb);
            }
        }
    }
    // Resolving an original can block on a network folder. Only do this on
    // the decode thread, and only if the current preview could not be used.
    let img_path = crate::ingest::cache_mgr::safe_join_no_symlinks(
        Path::new(&src.folder_root_path),
        &src.primary_rel_path,
    )
    .ok_or_else(|| AppError::not_found("Invalid media file path."))?;
    if !img_path.is_file() {
        return Err(AppError::not_found("Media file does not exist on disk."));
    }
    decode_image_to_srgb(&img_path)
        .map_err(|e| AppError::internal(format!("Failed to decode face source: {e}")))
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
        .write(move |conn| {
            people_history::record(
                conn,
                "Edit person",
                Scope {
                    people: vec![person_id.clone()],
                    faces: vec![],
                },
                |db, _| repo::people::update_person(db, &person_id, &req, now_ms),
            )
        })
        .await?
        .ok_or_else(|| AppError::not_found("Person not found."))?;
    // A rename can merge people and hiding takes a person out of matching.
    state.resources.insights.people_changed();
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
    let dismissed = req.dismiss_ids;
    let versions = req.expected_versions;
    if dismissed
        .iter()
        .any(|id| id == &target_id || source_ids.contains(id))
    {
        return Err(AppError::validation("Conflicting answers for this person."));
    }

    let (person, merged_faces, merged_ids) = state
        .db
        .write(move |conn| {
            let mut people = source_ids.clone();
            people.push(target_id.clone());
            people_history::record(
                conn,
                "Merge people",
                Scope {
                    people,
                    faces: vec![],
                },
                |conn, _| {
                    let exists = |id: &str| -> Result<bool, DbError> {
                        Ok(conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM people WHERE id=?1)",
                            [id],
                            |r| r.get(0),
                        )?)
                    };
                    if !versions.is_empty() {
                        repo::people::check_versions(
                            conn,
                            std::iter::once(&target_id)
                                .chain(source_ids.iter())
                                .chain(dismissed.iter()),
                            &versions,
                        )?;
                    }
                    if !exists(&target_id)? {
                        return Err(DbError::NotFound("Target person not found.".into()));
                    }
                    for id in &dismissed {
                        if !exists(id)? {
                            return Err(DbError::InvalidArgument(
                                "People changed. Refresh your suggestions.".into(),
                            ));
                        }
                        repo::insights::dismiss_person_merge(conn, &target_id, id, now_ms)?;
                    }
                    let mut candidates = std::collections::BTreeSet::new();
                    for id in &source_ids {
                        if id != &target_id && exists(id)? {
                            candidates.insert(id.clone());
                        }
                    }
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
                    let mut merged_ids = Vec::new();
                    for id in candidates {
                        if !exists(&id)? {
                            merged_ids.push(id);
                        }
                    }
                    if !merged_ids.is_empty() {
                        recompute_person_centroid(conn, &faces_idx, &target_id, now_ms)?;
                    }
                    Ok((person, merged_faces, merged_ids))
                },
            )
        })
        .await?;
    state.resources.insights.people_changed();

    Ok(Json(MergePeopleResponse {
        merged_ids,
        person,
        merged_faces,
    }))
}

/// `POST /api/people/{id}/faces/{face_id}/reassign` (RequireAdmin).
pub async fn reassign_face(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath((person_id, face_id)): AxumPath<(String, String)>,
    Query(opts): Query<FaceAction>,
    ApiJson(req): ApiJson<ReassignFaceRequest>,
) -> Result<Json<ReassignFaceResponse>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let faces_idx = Arc::clone(state.ai.faces_index());

    let res = state
        .db
        .write(move |conn| {
            // Recheck on the writer before recording undo. A face ignored
            // elsewhere also has a NULL person_id, just like an unassigned face.
            let current = conn.query_row(
                "SELECT f.person_id, f.ignored OR a.is_hidden OR a.deleted_at_ms IS NOT NULL
                 FROM faces f JOIN assets a ON a.id=f.asset_id WHERE f.id=?1",
                [&face_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?)),
            ).optional()?;
            let Some((old, false)) = current else {
                return Err(DbError::Conflict("This face is no longer available.".into()));
            };
            if old.as_deref().unwrap_or("unassigned") != person_id {
                return Err(DbError::Conflict("This face has changed. Review its latest assignment.".into()));
            }
            if let Some(pid)=req.target_person_id.as_deref() {
                if conn.query_row("SELECT EXISTS(SELECT 1 FROM faces f JOIN faces other ON other.asset_id=f.asset_id
                        WHERE f.id=?1 AND other.id!=f.id AND other.person_id=?2)",[face_id.as_str(),pid],|r|r.get::<_,bool>(0))? {
                    return Err(DbError::Conflict("That person is already assigned in this photo.".into()));
                }
            }
            let people=old.into_iter().chain(req.target_person_id.clone()).collect();
            people_history::record(conn,"Correct face",Scope{people,faces:vec![face_id.clone()]},|conn,scope|{
            let (res, old_person_id) = repo::people::reassign_face_returning_old(
                conn,
                &face_id,
                req.target_person_id.as_deref(),
                req.new_person_name.as_deref(),
                now_ms,
            )?
            .ok_or_else(|| DbError::NotFound("Face not found.".to_string()))?;

            conn.execute("UPDATE faces SET ignored=?1 WHERE id=?2",truongphoto_db::rusqlite::params![opts.ignore && res.person_id.is_none(),face_id])?;
            if let Some(ref old_pid) = old_person_id {
                recompute_person_centroid(conn, &faces_idx, old_pid, now_ms)?;
            } else if !person_id.is_empty() && person_id != "unassigned" {
                let _ = recompute_person_centroid(conn, &faces_idx, &person_id, now_ms);
            }
            if let Some(ref new_pid) = res.person_id {
                if old_person_id.as_deref() != Some(new_pid.as_str()) {
                    if !scope.people.contains(new_pid){scope.people.push(new_pid.clone());}
                    recompute_person_centroid(conn, &faces_idx, new_pid, now_ms)?;
                    // Moving a face between people says they are different: automatic merging
                    // must never fold them back together.
                    if let Some(ref old_pid) = old_person_id {
                        repo::insights::dismiss_person_merge(conn, old_pid, new_pid, now_ms)?;
                    }
                }
            }
            Ok(res)
            })
        })
        .await?;
    state.resources.insights.people_changed();

    Ok(Json(res))
}

/// `POST /api/people/cluster` (RequireAdmin -> `202 Accepted` `ClusterFacesResponse`).
pub async fn cluster_people(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<ClusterFacesResponse>), AppError> {
    let _worker_guard = state.ai.worker_lock.lock().await;
    // Asked for by hand: look at every unassigned face again, not only new ones.
    state.resources.insights.people_changed();
    let mut res = run_face_clustering(&state).await?;
    // Asked for by hand: merge waiting groups now rather than on the background schedule.
    res.people_merged += crate::ai::worker::maybe_auto_merge_people(&state, false, true).await;
    Ok((StatusCode::ACCEPTED, Json(res)))
}

#[cfg(test)]
mod face_crop_tests {
    use super::face_crop_source;
    use image::{Rgb, RgbImage};

    #[test]
    fn a_new_face_never_uses_the_preview_from_before_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let previews = dir.path().join("previews/ab");
        std::fs::create_dir_all(&previews).unwrap();
        let original = dir.path().join("photo.png");
        let legacy = previews.join("abcdef.webp");
        let current = previews.join("abcdef-r2.webp");
        let mut src = truongphoto_db::repo::ai::FaceThumbSource {
            asset_id: "abcdef".into(),
            media_revision: 2,
            face_id: "face".into(),
            folder_root_path: dir.path().to_string_lossy().into_owned(),
            primary_rel_path: "photo.png".into(),
            bbox_x: 0.1,
            bbox_y: 0.1,
            bbox_w: 0.30,
            bbox_h: 0.25,
        };
        let pixels = |src: &truongphoto_db::repo::ai::FaceThumbSource| {
            face_crop_source(src, dir.path()).unwrap().get_pixel(0, 0).0
        };
        RgbImage::from_pixel(320, 240, Rgb([0, 255, 0]))
            .save(&legacy)
            .unwrap();
        RgbImage::from_pixel(640, 480, Rgb([255, 255, 0]))
            .save(&original)
            .unwrap();
        assert_eq!(pixels(&src), [255, 255, 0]);
        RgbImage::from_pixel(320, 240, Rgb([0, 0, 255]))
            .save(&current)
            .unwrap();
        assert_eq!(pixels(&src), [0, 0, 255]);
        src.bbox_w = 0.15;
        src.bbox_h = 0.15;
        assert_eq!(pixels(&src), [255, 255, 0]);
        src.bbox_w = 0.3;
        src.media_revision = 0;
        assert_eq!(pixels(&src), [0, 255, 0]);
    }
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

#[derive(Default, Deserialize)]
pub struct FaceAction {
    #[serde(default)]
    pub ignore: bool,
}

pub async fn asset_faces(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Vec<truongphoto_core::FaceView>>, AppError> {
    Ok(Json(
        state
            .db
            .read(move |db| repo::people::list_asset_faces(db, &rbac.scope, &id))
            .await?,
    ))
}
pub async fn sample_faces(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Vec<String>>, AppError> {
    let samples = state
        .db
        .read(move |db| repo::people::review_examples(db, &id))
        .await?;
    Ok(Json(samples))
}
pub async fn history(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Option<(i64, String)>>, AppError> {
    Ok(Json(state.db.read(people_history::latest).await?))
}
pub async fn undo(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<StatusCode, AppError> {
    state
        .db
        .write(move |db| people_history::undo(db, id))
        .await
        .map_err(|err| match err {
            DbError::InvalidArgument(message) if message == people_history::STALE_EDIT => {
                AppError::validation_with_details(message, serde_json::json!({"stale_entry":id}))
            }
            err => AppError::from(err),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn skip_stale(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Result<StatusCode, AppError> {
    state
        .db
        .write_bookkeeping(move |db| people_history::skip_stale(db, id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Earlier releases could assign several distinct faces in one photo to a
/// single profile. These can also be reflections, posters or composites, so
/// let an administrator compare the faces before changing any assignment.
#[derive(Serialize)]
pub struct AssignmentConflict {
    asset_id: String,
    person_id: String,
    name: Option<String>,
    face_ids: Vec<String>,
    total: i64,
}
#[derive(Deserialize)]
pub struct ConflictPage {
    #[serde(default)]
    offset: u32,
}
pub async fn assignment_conflicts(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    Query(page): Query<ConflictPage>,
) -> Result<Json<Vec<AssignmentConflict>>, AppError> {
    let rows=state.db.read(move |db|{
        let mut stmt=db.prepare("WITH repeated AS (
          SELECT f.asset_id,f.person_id,json_group_array(f.id ORDER BY (f.assigned_by='manual') DESC,
            coalesce(f.quality,0.3) DESC,f.det_score DESC,f.id) AS ids
          FROM faces f JOIN assets a ON a.id=f.asset_id
          WHERE f.ignored=0 AND f.person_id IS NOT NULL AND a.deleted_at_ms IS NULL AND a.is_hidden=0
          GROUP BY f.person_id,f.asset_id HAVING count(*)>1)
          SELECT r.asset_id,r.person_id,p.name,r.ids,COUNT(*) OVER() FROM repeated r
          JOIN people p ON p.id=r.person_id WHERE p.is_hidden=0
          ORDER BY (p.name IS NULL),r.person_id,r.asset_id LIMIT 100 OFFSET ?1")?;
        let mut rows=stmt.query([page.offset])?;
        let mut conflicts=Vec::new();
        while let Some(r)=rows.next()?{
            conflicts.push(AssignmentConflict{asset_id:r.get(0)?,person_id:r.get(1)?,name:r.get(2)?,
                face_ids:serde_json::from_str(&r.get::<_,String>(3)?)?,total:r.get(4)?});
        }
        Ok(conflicts)
    }).await?;
    Ok(Json(rows))
}
