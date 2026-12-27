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
use std::sync::atomic::Ordering;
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
    if state.resources.constrained() {
        return Err(AppError::conflict(
            "Similar photo search is paused to conserve memory.",
        ));
    }
    let epoch = state.resources.release_epoch.load(Ordering::Acquire);
    let started = std::time::Instant::now();
    let limit = q.limit.unwrap_or(60).clamp(1, 200);
    let scope = rbac.scope;
    let scope_for_load = scope.clone();
    let aid = asset_id.clone();
    let found = state.db.read(move|conn|{
        use truongphoto_db::rusqlite::OptionalExtension;
        let Some((own,_,_,_))=repo::assets::get_asset_with_files(conn,&scope,&aid)? else {return Ok(None)};
        let tier=repo::ai::get_ai_index_state(conn)?.active_vision_tier;
        let query_vid=conn.query_row("SELECT vector_id FROM vision_embeddings WHERE model_tier=?1 AND asset_id=?2 AND timestamp_ms=0",
            [tier.as_str(),aid.as_str()],|r|r.get::<_,u32>(0)).optional()?;
        let ids=if query_vid.is_some(){repo::insights::visible_photo_vectors(conn,&scope,tier,&aid,own.stack_group_id.as_deref())?}else{Default::default()};
        Ok(Some((tier,query_vid,ids)))
    }).await?;
    let Some((tier, query_vid, allowed)) = found else {
        return Err(AppError::not_found("Asset not found."));
    };
    let Some(query_vid) = query_vid else {
        return Err(AppError::not_found(
            "This photo has not been analyzed by AI yet, so similar photos can't be found.",
        ));
    };
    let host = state.clone();
    let disconnected = tokio_util::sync::CancellationToken::new();
    let _request = disconnected.clone().drop_guard();
    let (hits, mode) = tokio::task::spawn_blocking(move || {
        let _gate = host.resources.inference.read();
        let stop = || {
            disconnected.is_cancelled()
                || host.resources.constrained()
                || epoch != host.resources.release_epoch.load(Ordering::Acquire)
        };
        if stop() {
            return Err(AppError::conflict("Similar photo search stopped."));
        }
        let _span = host.resources.activity.search.start();
        let index = host
            .ai
            .vision_index(tier)
            .map_err(|e| AppError::internal(format!("Failed to open vision vector index: {e}")))?;
        let query = index
            .flat()
            .get_f32(query_vid)
            .ok_or_else(|| AppError::not_found("This photo's AI analysis is missing."))?;
        let (raw, mode) = index
            .search_hybrid_until(&query, &allowed, limit, stop)
            .map_err(|e| match e {
                truongphoto_ai::AiError::Cancelled => {
                    AppError::conflict("Similar photo search stopped.")
                }
                _ => AppError::internal(format!("Vector search failed: {e}")),
            })?;
        Ok::<_, AppError>((raw, mode))
    })
    .await
    .map_err(|e| AppError::internal(format!("Similar photos worker panicked: {e}")))??;

    // Resolve only the small result set, never a UUID map for the whole library.
    let (hits, mut by_id) = state
        .db
        .read(move |conn| {
            let slots = hits.iter().map(|(vid, _)| *vid).collect::<Vec<_>>();
            let mappings = repo::ai::resolve_vision_vector_ids(conn, tier, &slots)?;
            let hits = hits
                .into_iter()
                .filter_map(|(vid, score)| mappings.get(&vid).map(|(id, _)| (id.clone(), score)))
                .collect::<Vec<_>>();
            let ids = hits.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
            let map = repo::search::load_asset_summaries_by_ids(conn, &scope_for_load, &ids)?;
            let mut items: Vec<_> = map.into_values().collect();
            repo::stacks::hydrate_stack_summaries(conn, &scope_for_load, &mut items)?;
            Ok((
                hits,
                items
                    .into_iter()
                    .map(|s| (s.id.clone(), s))
                    .collect::<HashMap<_, _>>(),
            ))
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
