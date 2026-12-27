//! Clean up: duplicate photos and possibly blurry photos.

use crate::error::{ApiJson, AppError};
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{extract::State, http::StatusCode, Json};
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_ai::l2_normalize;
use truongphoto_core::RbacScope;
use truongphoto_core::{
    AssetIdsPayload, BlurryPhoto, BlurryPhotosResponse, DismissDuplicatesRequest, DuplicateGroup,
    DuplicatesResponse,
};
use truongphoto_db::repo;

const MAX_DUPLICATE_GROUPS: usize = 1_000;

/// A duplicate group as `(asset ids, identical fingerprints, sharpness per asset)`.
type DuplicateGroupIds = (Vec<String>, bool, Vec<Option<f32>>);

/// `GET /api/duplicates` (Authenticated + RbacContext): groups of photos that look the same.
pub async fn list_duplicates(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<DuplicatesResponse>, AppError> {
    let scope = rbac.scope;
    let memo = &state.resources.insights.duplicates;
    let key = scope.clone();
    let _building = memo.building.lock().await;
    let generation = state.db.any_generation();
    if let Some(hit) = memo.get(&key, generation) {
        return Ok(Json(hit));
    }
    let epoch = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let scope_for_load = scope.clone();
    let (candidates, dismissed, tier) = state
        .db
        .read(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let candidates = repo::insights::list_duplicate_candidates(&tx, &scope)?;
            let dismissed = repo::insights::list_duplicate_dismissals(&tx)?;
            let tier = repo::ai::get_ai_index_state(&tx)?.active_vision_tier;
            Ok((candidates, dismissed, tier))
        })
        .await?;
    // AI image embeddings confirm fingerprint matches and catch crops/edits; without an index
    // (AI analysis not run yet) grouping falls back to fingerprints alone.
    let ai = state.ai.clone();
    let (groups, ids, total_groups) = tokio::task::spawn_blocking(move || {
        let index = if candidates.iter().any(|c| c.vector_id.is_some()) {
            truongphoto_ai::VectorCoverage::open(
                ai.vectors_dir(),
                &format!("vision_{}", tier.as_str()),
                tier.dim(),
            )?
        } else {
            None
        };
        // A fixed number of slots bounds memory independently of library size.
        // A collision replaces only that slot. Arc keeps the other side alive.
        const SLOTS: usize = 1024;
        let mut cache = vec![None::<(u32, Arc<Vec<f32>>)>; SLOTS];
        let mut vector = |vid: u32| -> std::io::Result<Option<Arc<Vec<f32>>>> {
            let Some(index) = index.as_ref() else {
                return Ok(None);
            };
            let slot = &mut cache[vid as usize % SLOTS];
            if let Some((key, v)) = slot {
                if *key == vid {
                    return Ok(Some(v.clone()));
                }
            }
            let Some(row) = index.get_f32(vid)? else {
                return Ok(None);
            };
            let vec = Arc::new(l2_normalize(&row));
            *slot = Some((vid, vec.clone()));
            Ok(Some(vec))
        };
        let similarity = |a: usize, b: usize| -> std::io::Result<Option<f32>> {
            let (Some(a), Some(b)) = (candidates[a].vector_id, candidates[b].vector_id) else {
                return Ok(None);
            };
            let (Some(va), Some(vb)) = (vector(a)?, vector(b)?) else {
                return Ok(None);
            };
            Ok(Some(truongphoto_ai::vector::flat_store::dot_f32(&va, &vb)))
        };
        let mut groups = repo::insights::try_group_duplicates(&candidates, &dismissed, similarity)?;
        let total_groups = groups.len() as u64;
        groups.truncate(MAX_DUPLICATE_GROUPS);
        let out: Vec<DuplicateGroupIds> = groups
            .into_iter()
            .map(|(members, identical)| {
                let sharpness = members.iter().map(|&i| candidates[i].sharpness).collect();
                let ids = members
                    .into_iter()
                    .map(|i| candidates[i].id.clone())
                    .collect();
                (ids, identical, sharpness)
            })
            .collect();
        let ids: Vec<String> = out.iter().flat_map(|(m, _, _)| m.iter().cloned()).collect();
        Ok::<_, truongphoto_ai::AiError>((out, ids, total_groups))
    })
    .await
    .map_err(|e| AppError::internal(format!("Duplicate finder worker panicked: {e}")))?
    .map_err(|e| AppError::internal(format!("Could not read duplicate comparison data: {e}")))?;

    let summaries = state
        .db
        .read(move |conn| {
            let map = repo::search::load_asset_summaries_by_ids(conn, &scope_for_load, &ids)?;
            let mut items: Vec<_> = map.into_values().collect();
            repo::stacks::hydrate_stack_summaries(conn, &scope_for_load, &mut items)?;
            Ok(items)
        })
        .await?;
    let mut by_id: HashMap<String, _> = summaries.into_iter().map(|s| (s.id.clone(), s)).collect();

    let mut total_assets = 0u64;
    let groups: Vec<DuplicateGroup> = groups
        .into_iter()
        .filter_map(|(members, identical, sharp)| {
            let (items, sharpness): (Vec<_>, Vec<_>) = members
                .iter()
                .zip(sharp)
                .filter_map(|(id, s)| by_id.remove(id).map(|item| (item, s)))
                .unzip();
            (items.len() > 1).then(|| {
                total_assets += items.len() as u64;
                DuplicateGroup {
                    items,
                    identical,
                    sharpness,
                }
            })
        })
        .collect();

    let response = DuplicatesResponse {
        groups,
        total_assets,
        total_groups,
    };
    if response.total_assets <= 4_000
        && !state.resources.constrained()
        && generation == state.db.any_generation()
        && epoch
            == state
                .resources
                .release_epoch
                .load(std::sync::atomic::Ordering::Acquire)
    {
        memo.put(key, generation, &response);
    }
    Ok(Json(response))
}

/// `POST /api/duplicates/dismiss` (RequireContributor): these photos are not duplicates.
pub async fn dismiss_duplicates(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<DismissDuplicatesRequest>,
) -> Result<StatusCode, AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required.",
        ));
    }
    if req.asset_ids.len() < 2 || req.asset_ids.len() > 500 {
        return Err(AppError::validation("asset_ids must list 2 to 500 photos."));
    }
    ensure_assets_in_scope(&state, &rbac.scope, &req.asset_ids).await?;
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            repo::insights::dismiss_duplicates(&tx, &req.asset_ids, now_ms)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Photos scoring below this are listed as possibly blurry (about 1% of a typical library).
const BLURRY_MAX_SHARPNESS: f32 = 40.0;

const MAX_BLURRY: usize = 500;

/// `GET /api/cleanup/blurry` (Authenticated + RbacContext): possibly blurry photos.
pub async fn list_blurry(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<BlurryPhotosResponse>, AppError> {
    let scope = rbac.scope;
    let rows = state
        .db
        .read(move |conn| {
            repo::insights::list_blurry_photos(conn, &scope, BLURRY_MAX_SHARPNESS, MAX_BLURRY)
        })
        .await?;
    Ok(Json(BlurryPhotosResponse {
        items: rows
            .into_iter()
            .map(|(asset, sharpness)| BlurryPhoto { asset, sharpness })
            .collect(),
    }))
}

/// `POST /api/cleanup/blurry/keep` (RequireContributor): keep these photos, stop listing them.
pub async fn keep_blurry(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<AssetIdsPayload>,
) -> Result<StatusCode, AppError> {
    if !rbac.auth.user.role.can_contribute() {
        return Err(AppError::forbidden(
            "Contributor or Administrator privileges are required.",
        ));
    }
    if req.asset_ids.is_empty() || req.asset_ids.len() > 2_000 {
        return Err(AppError::validation(
            "asset_ids must list 1 to 2000 photos.",
        ));
    }
    ensure_assets_in_scope(&state, &rbac.scope, &req.asset_ids).await?;
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| repo::insights::keep_blurry_photos(conn, &req.asset_ids, now_ms))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Rejects the request unless every asset exists and is visible to the caller, so users can't
/// change cleanup lists for photos outside their folders.
async fn ensure_assets_in_scope(
    state: &AppState,
    scope: &RbacScope,
    asset_ids: &[String],
) -> Result<(), AppError> {
    let scope = scope.clone();
    let ids = asset_ids.to_vec();
    let unique: std::collections::HashSet<&String> = asset_ids.iter().collect();
    let expected = unique.len();
    let found = state
        .db
        .read(move |conn| repo::search::load_asset_summaries_by_ids(conn, &scope, &ids))
        .await?
        .len();
    if found != expected {
        return Err(AppError::not_found("Some of these photos were not found."));
    }
    Ok(())
}
