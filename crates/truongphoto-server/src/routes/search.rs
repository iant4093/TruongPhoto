use crate::error::{ApiJson, AppError};
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{extract::State, Json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use truongphoto_ai::{collapse_video_keyframes, AiError, KeyframeHit};
use truongphoto_core::{
    AiTier, AssetSummary, PlannerMode, SearchHit, SearchMode, SearchRequest, SearchResponse,
};
use truongphoto_db::repo;

const DEFAULT_LIMIT: usize = 60;
const MAX_LIMIT: usize = 500;

fn tier_min_semantic_score(tier: AiTier) -> f32 {
    match tier {
        AiTier::Tier1 => 0.075,
        AiTier::Tier2 | AiTier::Tier3 => 0.080,
    }
}

#[derive(Clone)]
struct PendingHit {
    asset_id: String,
    score: f32,
    timestamp_sec: Option<f64>,
    match_reasons: Vec<String>,
    ocr_snippet: Option<String>,
}

fn slice_has_score_variance(scores: impl Iterator<Item = f32>) -> bool {
    let mut min_s = f32::INFINITY;
    let mut max_s = f32::NEG_INFINITY;
    for s in scores {
        if s.is_finite() {
            if s < min_s {
                min_s = s;
            }
            if s > max_s {
                max_s = s;
            }
        }
    }
    min_s.is_finite() && max_s.is_finite() && (max_s - min_s) > 1e-4
}

fn compare_sort_keys(
    sort_by: &str,
    a_id: &str,
    b_id: &str,
    a_score: f32,
    b_score: f32,
    has_score_variance: bool,
    keys: &HashMap<String, repo::search::AssetSortKey>,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ka = keys.get(a_id);
    let kb = keys.get(b_id);
    let cmp_opt_f64 = |oa: Option<f64>, ob: Option<f64>, asc: bool| -> Ordering {
        match (oa, ob) {
            (Some(x), Some(y)) => {
                if asc {
                    x.total_cmp(&y)
                } else {
                    y.total_cmp(&x)
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    };
    let cmp_opt_i64 = |oa: Option<i64>, ob: Option<i64>, asc: bool| -> Ordering {
        match (oa, ob) {
            (Some(x), Some(y)) => {
                if asc {
                    x.cmp(&y)
                } else {
                    y.cmp(&x)
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    };

    let primary = match sort_by {
        "best" => match (ka, kb) {
            (Some(a), Some(b)) => {
                // Use a single slice-wide `has_score_variance` flag so `"best"` defines a strict
                // total order (never violating transitivity across pairs in `sort_unstable_by`).
                if has_score_variance {
                    let a_eff = a_score
                        + if a.is_favorite { 0.06 } else { 0.0 }
                        + (a.rating as f32) * 0.015;
                    let b_eff = b_score
                        + if b.is_favorite { 0.06 } else { 0.0 }
                        + (b.rating as f32) * 0.015;
                    b_eff
                        .total_cmp(&a_eff)
                        .then_with(|| cmp_opt_f64(a.aperture_f, b.aperture_f, true))
                        .then_with(|| b.capture_at_ms.cmp(&a.capture_at_ms))
                } else {
                    b.is_favorite
                        .cmp(&a.is_favorite)
                        .then_with(|| b.rating.cmp(&a.rating))
                        .then_with(|| cmp_opt_f64(a.aperture_f, b.aperture_f, true))
                        .then_with(|| b.capture_at_ms.cmp(&a.capture_at_ms))
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        "capture_desc" => match (ka, kb) {
            (Some(a), Some(b)) => b.capture_at_ms.cmp(&a.capture_at_ms),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        "capture_asc" => match (ka, kb) {
            (Some(a), Some(b)) => a.capture_at_ms.cmp(&b.capture_at_ms),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        "focal_asc" => cmp_opt_f64(
            ka.and_then(|k| k.focal_length_mm),
            kb.and_then(|k| k.focal_length_mm),
            true,
        ),
        "focal_desc" => cmp_opt_f64(
            ka.and_then(|k| k.focal_length_mm),
            kb.and_then(|k| k.focal_length_mm),
            false,
        ),
        "iso_desc" => cmp_opt_i64(ka.and_then(|k| k.iso), kb.and_then(|k| k.iso), false),
        "iso_asc" => cmp_opt_i64(ka.and_then(|k| k.iso), kb.and_then(|k| k.iso), true),
        "aperture_asc" => cmp_opt_f64(
            ka.and_then(|k| k.aperture_f),
            kb.and_then(|k| k.aperture_f),
            true,
        ),
        "shutter_asc" => cmp_opt_f64(
            ka.and_then(|k| k.shutter_speed_sec),
            kb.and_then(|k| k.shutter_speed_sec),
            true,
        ),
        "shutter_desc" => cmp_opt_f64(
            ka.and_then(|k| k.shutter_speed_sec),
            kb.and_then(|k| k.shutter_speed_sec),
            false,
        ),
        "duration_desc" => cmp_opt_i64(
            ka.and_then(|k| k.duration_ms),
            kb.and_then(|k| k.duration_ms),
            false,
        ),
        _ => Ordering::Equal,
    };

    primary
        .then_with(|| b_score.total_cmp(&a_score))
        .then_with(|| a_id.cmp(b_id))
}

fn sql_assets_to_hits(assets: Vec<AssetSummary>, has_query: bool) -> Vec<SearchHit> {
    let reasons = if has_query {
        vec!["Filter".to_string()]
    } else {
        Vec::new()
    };
    assets
        .into_iter()
        .map(|asset| SearchHit {
            asset,
            score: 1.0,
            timestamp_sec: None,
            match_reasons: reasons.clone(),
            ocr_snippet: None,
        })
        .collect()
}

/// `POST /api/search` (AuthSession + RbacContext; strict RBAC across SQL filters, RoaringBitmap vectors, and FTS5 OCR).
pub async fn search_library(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    ApiJson(page): ApiJson<SearchPageRequest>,
) -> Result<Json<SearchPage>, AppError> {
    Ok(Json(
        search_page(&state, &rbac, page, true, None, true).await?,
    ))
}

const MAX_RANKED: usize = 12_000;
#[derive(serde::Deserialize)]
pub struct SearchPageRequest {
    #[serde(flatten)]
    request: SearchRequest,
    #[serde(default)]
    cursor: Option<Cursor>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Cursor {
    Sql { after: repo::search::SearchAfter },
    Ranked { token: String, position: usize },
}

#[derive(serde::Serialize)]
pub struct SearchPage {
    #[serde(flatten)]
    response: SearchResponse,
    next_cursor: Option<Cursor>,
    /// More matches may exist beyond the current ranked candidate window.
    partial: bool,
}

struct Ranking {
    items: Vec<PendingHit>,
    planner: PlannerMode,
    partial: bool,
}
impl Ranking {
    fn empty() -> Self {
        Self {
            items: Vec::new(),
            planner: PlannerMode::SqlOnly,
            partial: false,
        }
    }
}

pub(crate) struct Snapshot {
    at: Instant,
    key: String,
    token: String,
    window: usize,
    ranking: Arc<Ranking>,
}

impl Snapshot {
    pub(crate) fn fresh(&self) -> bool {
        self.at.elapsed().as_secs() < 600
    }
}

fn validate_search_request(req: &SearchRequest) -> Result<(), AppError> {
    if req.person_ids.as_ref().is_some_and(|v| v.len() > 50)
        || req
            .exclude_person_ids
            .as_ref()
            .is_some_and(|v| v.len() > 50)
        || req.tags.as_ref().is_some_and(|v| v.len() > 50)
    {
        return Err(AppError::validation(
            "Filter arrays (person_ids, exclude_person_ids, tags) cannot exceed 50 items.",
        ));
    }
    for (name, val) in [
        ("focal_length_min_mm", req.focal_length_min_mm),
        ("focal_length_max_mm", req.focal_length_max_mm),
        ("aperture_min_f", req.aperture_min_f),
        ("aperture_max_f", req.aperture_max_f),
        ("shutter_speed_min_sec", req.shutter_speed_min_sec),
        ("shutter_speed_max_sec", req.shutter_speed_max_sec),
    ] {
        if let Some(v) = val {
            if !v.is_finite() || v <= 0.0 {
                return Err(AppError::validation(format!(
                    "{name} must be a finite positive number."
                )));
            }
        }
    }
    if let Some(orient) = req
        .orientation
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !matches!(
            orient.to_ascii_lowercase().as_str(),
            "portrait"
                | "vertical"
                | "landscape"
                | "horizontal"
                | "square"
                | "panorama"
                | "panoramic"
        ) {
            return Err(AppError::validation(
                "orientation must be portrait, landscape, square, or panorama.",
            ));
        }
    }
    if let Some(sort) = req
        .sort_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !matches!(
            sort.to_ascii_lowercase().as_str(),
            "best"
                | "capture_desc"
                | "capture_asc"
                | "focal_asc"
                | "focal_desc"
                | "iso_desc"
                | "iso_asc"
                | "aperture_asc"
                | "shutter_asc"
                | "shutter_desc"
                | "duration_desc"
        ) {
            return Err(AppError::validation("unsupported sort_by value."));
        }
    }
    Ok(())
}

/// Shared RBAC-enforced Hybrid Search engine used by both `POST /api/search` and
/// `POST /api/chat/sessions/{id}/messages`.
pub(crate) async fn execute_hybrid_search(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    req: SearchRequest,
    allow_inference: bool,
    lease: Option<Arc<crate::ai::resources::Lease>>,
) -> Result<SearchResponse, AppError> {
    Ok(search_page(
        state,
        rbac,
        SearchPageRequest {
            request: req,
            cursor: None,
        },
        allow_inference,
        lease,
        false,
    )
    .await?
    .response)
}

async fn search_page(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    page: SearchPageRequest,
    allow_inference: bool,
    lease: Option<Arc<crate::ai::resources::Lease>>,
    cache: bool,
) -> Result<SearchPage, AppError> {
    let mut req = page.request;
    validate_search_request(&req)?;
    let started = Instant::now();
    let limit = (req.limit.unwrap_or(DEFAULT_LIMIT as u32) as usize).clamp(1, MAX_LIMIT);
    let mut offset = req.offset.unwrap_or(0) as usize;
    let trimmed = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    if req.mode == SearchMode::Filters || trimmed.is_none() {
        let after = match page.cursor {
            Some(Cursor::Sql { after }) => Some(after),
            None => None,
            _ => {
                return Err(AppError::validation(
                    "Start a new search after changing filters.",
                ))
            }
        };
        let has_query = trimmed.is_some();
        let scope = rbac.scope.clone();
        let sql = state
            .db
            .read(move |db| repo::search::sql_search_page(db, &scope, &req, after.as_ref()))
            .await?;
        return Ok(SearchPage {
            response: SearchResponse {
                items: sql_assets_to_hits(sql.items, has_query),
                total_count: sql.total,
                planner_mode: PlannerMode::SqlOnly,
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
            next_cursor: sql.after.map(|after| Cursor::Sql { after }),
            partial: false,
        });
    }
    req.offset = None;
    req.limit = None;
    let key =
        blake3::hash(format!("{:?}:{:?}:{:?}", rbac.auth.user.id, rbac.scope, req).as_bytes())
            .to_hex()
            .to_string();
    let existing = match page.cursor {
        Some(Cursor::Ranked { token, position }) => {
            let memo = state.resources.search_pages.lock();
            let saved = memo
                .iter()
                .find(|s| {
                    s.token == token
                        && s.key == key
                        && position <= s.ranking.items.len()
                        && s.fresh()
                })
                .ok_or_else(|| {
                    AppError::conflict("Results expired. Run the search again to refresh them.")
                })?;
            offset = position;
            Some((saved.window, saved.ranking.clone(), token))
        }
        None => None,
        _ => {
            return Err(AppError::validation(
                "Start a new search after changing filters.",
            ))
        }
    };
    // A ranking contains only match information. Each page must load its
    // current asset summaries under the caller's folder permissions again.
    let (mut window, mut ranked, token) = if let Some(previous) = existing {
        previous
    } else {
        let window = offset.saturating_add(limit).clamp(MAX_LIMIT, MAX_RANKED);
        let results = rank(state, rbac, &req, window, allow_inference, lease.clone()).await?;
        (window, Arc::new(results), uuid::Uuid::new_v4().to_string())
    };
    // Widen the candidate pool only when the user reaches its end. Keep
    // the delivered prefix in its original order even if scores changed.
    while cache
        && ranked.partial
        && window < MAX_RANKED
        && offset.saturating_add(limit) > ranked.items.len()
    {
        window = (window * 2).min(MAX_RANKED);
        let mut more = rank(state, rbac, &req, window, allow_inference, lease.clone()).await?;
        let mut merged = ranked.items.clone();
        let ids = merged
            .iter()
            .map(|h| h.asset_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        more.items.retain(|h| !ids.contains(h.asset_id.as_str()));
        drop(ids);
        merged.append(&mut more.items);
        if merged.len() > MAX_RANKED {
            more.partial = true;
            merged.truncate(MAX_RANKED);
        }
        more.items = merged;
        ranked = Arc::new(more);
        if ranked.items.len() >= MAX_RANKED {
            break;
        }
    }
    let n = ranked.items.len();
    let end = offset.saturating_add(limit).min(n);
    let next =
        cache && (end < n || (end == n && ranked.partial && window < MAX_RANKED && n < MAX_RANKED));
    if cache {
        let mut memo = state.resources.search_pages.lock();
        memo.retain(|s| s.token != token && s.fresh());
        if next {
            // Cap retained search state independently of library size.
            while memo.len() >= 6
                || n + memo.iter().map(|s| s.ranking.items.len()).sum::<usize>() > MAX_RANKED * 2
            {
                if memo.pop_front().is_none() {
                    break;
                }
            }
            memo.push_back(Snapshot {
                at: Instant::now(),
                key,
                token: token.clone(),
                window,
                ranking: ranked.clone(),
            });
        }
    }
    let items = if offset < end {
        hydrate_page(state, rbac, &ranked.items[offset..end]).await?
    } else {
        Vec::new()
    };
    Ok(SearchPage {
        response: SearchResponse {
            items,
            total_count: n as i64,
            planner_mode: ranked.planner,
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        next_cursor: next.then_some(Cursor::Ranked {
            token,
            position: end,
        }),
        partial: ranked.partial,
    })
}

async fn rank(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    req: &SearchRequest,
    fetch_window: usize,
    allow_inference: bool,
    lease: Option<Arc<crate::ai::resources::Lease>>,
) -> Result<Ranking, AppError> {
    let query_str = req.query.as_deref().unwrap_or_default().trim().to_owned();
    let trimmed_ocr_query = req
        .ocr_query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if req.mode == SearchMode::Ocr {
        let scope = rbac.scope.clone();
        let req_clone = req.clone();
        let q_clone = query_str.clone();
        let ocr_hits = state
            .db
            .read(move |conn| {
                repo::search::filtered_ocr(conn, &scope, &q_clone, &req_clone, fetch_window)
            })
            .await?;

        let partial = ocr_hits.len() >= fetch_window;
        let items = ocr_hits
            .into_iter()
            .map(|(asset_id, score, snippet)| PendingHit {
                asset_id,
                score,
                timestamp_sec: None,
                match_reasons: vec!["OCR".to_string()],
                ocr_snippet: Some(snippet),
            })
            .collect();
        return order_hits(state, rbac, req, items, PlannerMode::SqlOnly, partial).await;
    }

    // Semantic or Hybrid mode
    let scope = rbac.scope.clone();
    let req_clone = req.clone();
    let q_clone = query_str.clone();
    let explicit_ocr_constraint = req.mode == SearchMode::Hybrid && trimmed_ocr_query.is_some();
    let ocr_q_clone = trimmed_ocr_query.unwrap_or_else(|| query_str.clone());
    let want_ocr = req.mode == SearchMode::Hybrid;

    let epoch = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let allow_vectors = allow_inference && !state.resources.constrained();
    let (active_tier, vector_ids, ocr_hits, metadata_hits) = state
        .db
        .read(move |conn| {
            let ai_state = repo::ai::get_ai_index_state(conn)?;
            let tier = ai_state.active_vision_tier;
            let ocr = if want_ocr {
                repo::search::filtered_ocr(conn, &scope, &ocr_q_clone, &req_clone, fetch_window)?
            } else {
                Vec::new()
            };
            let vector_ids = if !allow_vectors {
                Default::default()
            } else if explicit_ocr_constraint {
                    let mut scoped_vids = Vec::new();
                    let tier_str = tier.as_str();
                    let mut stmt = conn.prepare(
                        "SELECT vector_id FROM vision_embeddings WHERE model_tier = ?1 AND asset_id = ?2",
                    )?;
                    for (aid, _, _) in &ocr {
                        let rows = stmt.query_map(truongphoto_db::rusqlite::params![tier_str, aid], |r| {
                            r.get::<_, i64>(0)
                        })?;
                        for vid in rows {
                            if let Ok(v) = u32::try_from(vid?) {
                                scoped_vids.push(v);
                            }
                        }
                    }
                scoped_vids.into_iter().collect()
            } else {
                repo::search::filtered_vector_ids(conn,&scope,&req_clone,tier)?
            };
            let meta = if want_ocr && !explicit_ocr_constraint {
                repo::search::search_metadata_matches(
                    conn,
                    &scope,
                    &req_clone,
                    &q_clone,
                    fetch_window,
                )?
            } else {
                Vec::new()
            };
            Ok((tier, vector_ids, ocr, meta))
        })
        .await?;

    if explicit_ocr_constraint && ocr_hits.is_empty() {
        return Ok(Ranking::empty());
    }

    let mut vector_tail = None;
    let mut partial = ocr_hits.len() >= fetch_window || metadata_hits.len() >= fetch_window;
    let (collapsed, planner_mode) = if vector_ids.is_empty() || state.resources.constrained() {
        if !want_ocr {
            return Ok(Ranking::empty());
        }
        // Fall through into unified OCR + Metadata fusion with empty semantic hits.
        (Vec::new(), PlannerMode::SqlOnly)
    } else {
        let pipeline = Arc::clone(state.ai.pipeline());
        let q_embed = query_str.clone();
        let host = state.clone();
        let chat = lease.clone();
        let embed_res = tokio::task::spawn_blocking(move || {
            let _gate = host.resources.inference.read();
            if host.resources.constrained()
                || epoch
                    != host
                        .resources
                        .release_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                || chat.as_ref().is_some_and(|l| l.cancel.is_cancelled())
            {
                return Err(AiError::Cancelled);
            }
            let _span = host.resources.activity.search.start();
            let started = Instant::now();
            let result = pipeline.vision.embed_text(active_tier, &q_embed);
            if chat.is_some() {
                let finished = Instant::now();
                if let Some(used) = pipeline
                    .ort
                    .text_last_used(active_tier)
                    .filter(|at| (started..=finished).contains(at))
                {
                    host.resources.note_text_inference(active_tier, used);
                }
            }
            result
        })
        .await
        .map_err(|e| AppError::internal(format!("Search text embed worker panicked: {e}")))?;

        if lease.as_ref().is_some_and(|l| l.cancel.is_cancelled()) {
            return Err(AppError::conflict("Request stopped."));
        }
        match embed_res {
            Ok(q_vec) => {
                let host = state.clone();
                let chat = lease.clone();
                let disconnected = tokio_util::sync::CancellationToken::new();
                let _request = disconnected.clone().drop_guard();
                let has_explicit_sort =
                    req.sort_by.as_deref().is_some_and(|s| !s.trim().is_empty());
                let fetch_k = if has_explicit_sort {
                    fetch_window.saturating_mul(2)
                } else {
                    fetch_window
                }
                .min(MAX_RANKED);
                let available = vector_ids.len() as usize;
                let allowed_vids = vector_ids;

                let (raw_vec_hits, mode) = tokio::task::spawn_blocking(move || {
                    // Unload drains vector readers as well as text inference. Recheck
                    // the epoch after acquiring the guard in case we were queued.
                    let _gate = host.resources.inference.read();
                    let stop = || {
                        disconnected.is_cancelled()
                            || host.resources.constrained()
                            || epoch
                                != host
                                    .resources
                                    .release_epoch
                                    .load(std::sync::atomic::Ordering::Acquire)
                            || chat.as_ref().is_some_and(|l| l.cancel.is_cancelled())
                    };
                    if stop() {
                        return Err(AiError::Cancelled);
                    }
                    let _span = host.resources.activity.search.start();
                    let chat_timeout = chat.is_some()
                        && host.resources.policy.read().mode
                            == crate::ai::resources::Mode::Balanced;
                    host.ai
                        .vision_for_search(active_tier, chat_timeout)?
                        .search_hybrid_until(&q_vec, &allowed_vids, fetch_k, stop)
                })
                .await
                .map_err(|e| AppError::internal(format!("Vector search worker panicked: {e}")))?
                .map_err(|e| match e {
                    AiError::Cancelled => AppError::conflict("Search stopped."),
                    _ => AppError::internal(format!("Vector search failed: {e}")),
                })?;

                if available > fetch_k
                    && raw_vec_hits.len() == fetch_k
                    && raw_vec_hits
                        .last()
                        .is_some_and(|(_, s)| *s > tier_min_semantic_score(active_tier))
                {
                    vector_tail = raw_vec_hits.last().map(|(_, s)| *s);
                }
                let vids: Vec<u32> = raw_vec_hits.iter().map(|(vid, _)| *vid).collect();
                let vid_map = state
                    .db
                    .read(move |conn| repo::ai::resolve_vision_vector_ids(conn, active_tier, &vids))
                    .await?;

                let keyframe_hits: Vec<KeyframeHit> = raw_vec_hits
                    .into_iter()
                    .filter_map(|(vector_id, score)| {
                        vid_map
                            .get(&vector_id)
                            .map(|(asset_id, timestamp_ms)| KeyframeHit {
                                vector_id,
                                asset_id: asset_id.clone(),
                                timestamp_ms: *timestamp_ms,
                                score,
                            })
                    })
                    .collect();

                let collapse_limit = keyframe_hits.len().max(1);
                (
                    collapse_video_keyframes(keyframe_hits, collapse_limit),
                    mode,
                )
            }
            Err(AiError::ModelNotInstalled(_)) | Err(AiError::Ort(_)) | Err(AiError::Cancelled) => {
                if !want_ocr {
                    return Ok(Ranking::empty());
                }
                // Gracefully degrade to fused OCR + deterministic metadata hits.
                (Vec::new(), PlannerMode::SqlOnly)
            }
            Err(e) => {
                return Err(AppError::internal(format!(
                    "Vision text embedding failed: {e}"
                )));
            }
        }
    };

    let meta_id_set: std::collections::HashSet<&str> = if want_ocr {
        metadata_hits.iter().map(String::as_str).collect()
    } else {
        std::collections::HashSet::new()
    };
    let has_meta_hits = !meta_id_set.is_empty();
    // When deterministic metadata (camera, lens, focal length, aperture, ISO, filename, folder, or
    // named person) matched the query, avoid polluting results with low-confidence SigLIP2 noise
    // for proper nouns / EXIF codes; still keep semantic boost on metadata matches and strong
    // visual matches (>= 0.12).
    const META_SEMANTIC_EXTRA_MIN_SCORE: f32 = 0.12;

    let tier_min = tier_min_semantic_score(active_tier);
    let top_semantic_score = collapsed.first().map(|h| h.score).unwrap_or(0.0);
    let broad_meta_vs_visual = want_ocr
        && !explicit_ocr_constraint
        && metadata_hits.len() > 40
        && top_semantic_score >= 0.14;
    // Dynamic relative cutoff trims low-relevance tail noise on larger vision tiers (Large/SO400M)
    // when strong visual matches exist, while always keeping at least the top 3 hits above `tier_min`.
    let relative_floor = if top_semantic_score >= 0.14 {
        tier_min
            .max(top_semantic_score * 0.62)
            .max(top_semantic_score - 0.065)
    } else {
        tier_min
    };

    partial |= vector_tail.is_some_and(|s| explicit_ocr_constraint || s >= relative_floor);
    let mut by_asset: HashMap<String, PendingHit> = HashMap::new();
    let mut kept_semantic = 0usize;
    for hit in collapsed {
        if hit.score <= tier_min {
            continue;
        }
        if !explicit_ocr_constraint && kept_semantic >= 3 && hit.score < relative_floor {
            continue;
        }
        if has_meta_hits
            && !broad_meta_vs_visual
            && !meta_id_set.contains(hit.asset_id.as_str())
            && hit.score < META_SEMANTIC_EXTRA_MIN_SCORE
        {
            continue;
        }
        kept_semantic += 1;
        let pct = (hit.score.clamp(0.0, 1.0) * 100.0).round() as i32;
        by_asset.insert(
            hit.asset_id.clone(),
            PendingHit {
                asset_id: hit.asset_id,
                score: hit.score,
                timestamp_sec: hit.timestamp_sec,
                match_reasons: vec![format!("Semantic {pct}%")],
                ocr_snippet: None,
            },
        );
    }

    if want_ocr {
        if explicit_ocr_constraint {
            // Explicit `ocr_query` combined with `query` ("coffee shop photos with text saying Starbucks")
            // intersects OCR matches with scoped semantic scores, ranking visual+OCR matches strictly
            // above OCR-only matches (e.g. plain paper receipts).
            let ocr_map: HashMap<String, (f32, String)> = ocr_hits
                .into_iter()
                .map(|(aid, sc, snip)| (aid, (sc, snip)))
                .collect();
            let mut intersected: HashMap<String, PendingHit> = HashMap::new();
            for (aid, (ocr_score, snippet)) in ocr_map {
                if let Some(mut existing) = by_asset.remove(&aid) {
                    existing.score =
                        1.0 + existing.score.max(ocr_score) + 0.25 * existing.score.min(ocr_score);
                    existing.match_reasons.push("OCR".to_string());
                    existing.ocr_snippet = Some(snippet);
                    intersected.insert(aid, existing);
                } else {
                    intersected.insert(
                        aid.clone(),
                        PendingHit {
                            asset_id: aid,
                            score: (ocr_score * 0.45).min(0.45),
                            timestamp_sec: None,
                            match_reasons: vec!["OCR".to_string()],
                            ocr_snippet: Some(snippet),
                        },
                    );
                }
            }
            by_asset = intersected;
        } else {
            for (asset_id, ocr_score, snippet) in ocr_hits {
                if let Some(existing) = by_asset.get_mut(&asset_id) {
                    existing.score =
                        existing.score.max(ocr_score) + 0.25 * existing.score.min(ocr_score);
                    existing.match_reasons.push("OCR".to_string());
                    existing.ocr_snippet = Some(snippet);
                } else {
                    by_asset.insert(
                        asset_id.clone(),
                        PendingHit {
                            asset_id,
                            score: ocr_score,
                            timestamp_sec: None,
                            match_reasons: vec!["OCR".to_string()],
                            ocr_snippet: Some(snippet),
                        },
                    );
                }
            }

            // Fuse deterministic EXIF/camera/lens/filename/tag/person matches in Hybrid mode so queries
            // like "canon r7", "12mm", "f/1.4", "iso 6400", or "Portland Zoo" always surface exact matches.
            // When broad metadata matches (>40) coincide with strong visual matches (e.g. "apple" matching
            // 200+ iPhones vs real apples, or "Japan" matching a 300-photo trip), boost visual hits and
            // retain remaining metadata matches below the visual tier rather than dropping them.
            let broad_meta_vs_visual = broad_meta_vs_visual && !by_asset.is_empty();
            for (rank_idx, asset_id) in metadata_hits.into_iter().enumerate() {
                if broad_meta_vs_visual {
                    if let Some(existing) = by_asset.get_mut(&asset_id) {
                        existing.score += 0.04;
                        existing.match_reasons.push("Metadata".to_string());
                    } else {
                        let fallback_meta_score = (0.11 - (rank_idx as f32) * 0.00002).max(0.05);
                        by_asset.insert(
                            asset_id.clone(),
                            PendingHit {
                                asset_id,
                                score: fallback_meta_score,
                                timestamp_sec: None,
                                match_reasons: vec!["Metadata".to_string()],
                                ocr_snippet: None,
                            },
                        );
                    }
                    continue;
                }
                let meta_score = (0.85 - (rank_idx as f32) * 0.0005).max(0.50);
                if let Some(existing) = by_asset.get_mut(&asset_id) {
                    existing.score =
                        existing.score.max(meta_score) + 0.15 * existing.score.min(meta_score);
                    existing.match_reasons.push("Metadata".to_string());
                } else {
                    by_asset.insert(
                        asset_id.clone(),
                        PendingHit {
                            asset_id,
                            score: meta_score,
                            timestamp_sec: None,
                            match_reasons: vec!["Metadata".to_string()],
                            ocr_snippet: None,
                        },
                    );
                }
            }
        }
    }

    order_hits(
        state,
        rbac,
        req,
        by_asset.into_values().collect(),
        planner_mode,
        partial,
    )
    .await
}

async fn order_hits(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    req: &SearchRequest,
    mut combined: Vec<PendingHit>,
    planner_mode: PlannerMode,
    mut partial: bool,
) -> Result<Ranking, AppError> {
    if let Some(sort_key) = req
        .sort_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sort_norm = sort_key.to_ascii_lowercase();
        let all_ids: Vec<String> = combined.iter().map(|h| h.asset_id.clone()).collect();
        let scope_s = rbac.scope.clone();
        let sort_keys = state
            .db
            .read(move |conn| repo::search::load_asset_sort_keys(conn, &scope_s, &all_ids))
            .await?;
        let has_score_variance = slice_has_score_variance(combined.iter().map(|h| h.score));
        combined.sort_unstable_by(|a, b| {
            compare_sort_keys(
                &sort_norm,
                &a.asset_id,
                &b.asset_id,
                a.score,
                b.score,
                has_score_variance,
                &sort_keys,
            )
        });
    } else {
        combined.sort_unstable_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.asset_id.cmp(&b.asset_id))
        });
    }

    // One result per stack (RAW + JPG, edits), decided before counting and paging: dropping
    // them per page made pages come back short and "Load more" overlap and never finish.
    let stack_of = state
        .db
        .read(repo::stacks::stack_groups_of_stacked_assets)
        .await?;
    if !stack_of.is_empty() {
        let mut seen_groups = std::collections::HashSet::new();
        combined.retain(|hit| match stack_of.get(&hit.asset_id) {
            Some(group) => seen_groups.insert(group.clone()),
            None => true,
        });
    }

    if combined.len() > MAX_RANKED {
        partial = true;
        combined.truncate(MAX_RANKED);
    }
    Ok(Ranking {
        items: combined,
        planner: planner_mode,
        partial,
    })
}

async fn hydrate_page(
    state: &Arc<AppState>,
    rbac: &RbacContext,
    page: &[PendingHit],
) -> Result<Vec<SearchHit>, AppError> {
    let page_ids: Vec<String> = page.iter().map(|h| h.asset_id.clone()).collect();
    let scope = rbac.scope.clone();

    let mut summaries = state
        .db
        .read(move |conn| {
            let mut map = repo::search::load_asset_summaries_by_ids(conn, &scope, &page_ids)?;
            let mut vals: Vec<AssetSummary> = map.values().cloned().collect();
            repo::stacks::hydrate_stack_summaries(conn, &scope, &mut vals)?;
            for v in vals {
                map.insert(v.id.clone(), v);
            }
            Ok(map)
        })
        .await?;

    let mut seen_stacks = std::collections::HashSet::new();
    let mut items = Vec::with_capacity(page.len());
    for hit in page {
        if let Some(asset) = summaries.remove(&hit.asset_id) {
            if let Some(gid) = asset.stack_group_id.as_ref() {
                if !seen_stacks.insert(gid.clone()) {
                    continue;
                }
            }
            items.push(SearchHit {
                asset,
                score: hit.score,
                timestamp_sec: hit.timestamp_sec,
                match_reasons: hit.match_reasons.clone(),
                ocr_snippet: hit.ocr_snippet.clone(),
            });
        }
    }

    Ok(items)
}
