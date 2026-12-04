//! Find similar photos by AI image embeddings.

use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    Json,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_core::{SearchHit, SearchResponse};
use truongphoto_db::repo;

/// Query string for `GET /api/assets/{id}/similar`.
#[derive(Debug, Deserialize, Default)]
pub struct SimilarQuery {
    pub limit: Option<usize>,
}

/// `GET /api/assets/{id}/similar?limit` (Authenticated + RbacContext): photos that look like
/// this one according to the AI image embeddings (other versions in its stack excluded).
pub async fn similar_assets(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    Query(q): Query<SimilarQuery>,
) -> Result<Json<SearchResponse>, AppError> {
    let started = std::time::Instant::now();
    let limit = q.limit.unwrap_or(60).clamp(1, 200);
    let scope = rbac.scope;
    let scope_for_load = scope.clone();
    let aid = asset_id.clone();
    let (tier, vids, tiles, own_group) = state
        .db
        .read(move |conn| {
            let tier = repo::ai::get_ai_index_state(conn)?.active_vision_tier;
            let vids = repo::insights::list_photo_vision_vector_ids(conn, tier)?;
            let tiles = repo::insights::list_visible_tiles(conn, &scope)?;
            let own = repo::assets::get_asset_with_files(conn, &scope, &aid)?;
            Ok((tier, vids, tiles, own))
        })
        .await?;
    let Some((own_summary, _, _, _)) = own_group else {
        return Err(AppError::not_found("Asset not found."));
    };
    let Some(&query_vid) = vids.get(&asset_id) else {
        return Err(AppError::not_found(
            "This photo has not been analyzed by AI yet, so similar photos can't be found.",
        ));
    };
    let index = state
        .ai
        .vision_index(tier)
        .map_err(|e| AppError::internal(format!("Failed to open vision vector index: {e}")))?;

    let own_group = own_summary.stack_group_id.clone();
    let (hits, mode) = tokio::task::spawn_blocking(move || {
        let query = index
            .flat()
            .get_f32(query_vid)
            .ok_or_else(|| AppError::not_found("This photo's AI analysis is missing."))?;
        let mut allowed = roaring::RoaringBitmap::new();
        let mut vid_to_id: HashMap<u32, String> = HashMap::new();
        for (id, group) in tiles {
            if id == asset_id || (group.is_some() && group == own_group) {
                continue;
            }
            if let Some(&vid) = vids.get(&id) {
                allowed.insert(vid);
                vid_to_id.insert(vid, id);
            }
        }
        let (raw, mode) = index
            .search_hybrid(&query, &allowed, limit)
            .map_err(|e| AppError::internal(format!("Vector search failed: {e}")))?;
        let hits: Vec<(String, f32)> = raw
            .into_iter()
            .filter_map(|(vid, score)| vid_to_id.get(&vid).map(|id| (id.clone(), score)))
            .collect();
        Ok::<_, AppError>((hits, mode))
    })
    .await
    .map_err(|e| AppError::internal(format!("Similar photos worker panicked: {e}")))??;

    let ids: Vec<String> = hits.iter().map(|(id, _)| id.clone()).collect();
    let mut by_id = state
        .db
        .read(move |conn| {
            let map = repo::search::load_asset_summaries_by_ids(conn, &scope_for_load, &ids)?;
            let mut items: Vec<_> = map.into_values().collect();
            repo::stacks::hydrate_stack_summaries(conn, &scope_for_load, &mut items)?;
            Ok(items
                .into_iter()
                .map(|s| (s.id.clone(), s))
                .collect::<HashMap<_, _>>())
        })
        .await?;
    let items: Vec<SearchHit> = hits
        .into_iter()
        .filter_map(|(id, score)| {
            by_id.remove(&id).map(|asset| SearchHit {
                asset,
                score,
                timestamp_sec: None,
                match_reasons: vec!["Looks similar".to_string()],
                ocr_snippet: None,
            })
        })
        .collect();
    Ok(Json(SearchResponse {
        total_count: items.len() as i64,
        items,
        planner_mode: mode,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }))
}
