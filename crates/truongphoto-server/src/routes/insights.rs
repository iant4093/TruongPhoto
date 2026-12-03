//! People merge suggestions, the duplicate finder, and "On this day" memories.

use crate::error::{ApiJson, AppError};
use crate::extractors::{RbacContext, RequireAdmin};
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_ai::{decode_centroid_le, l2_normalize};
use truongphoto_core::{
    AssetIdsPayload, BlurryPhoto, BlurryPhotosResponse, CreateSmartAlbumRequest,
    DismissDuplicatesRequest, DismissPersonMergeRequest, DuplicateGroup, DuplicatesResponse,
    NamedCount, OnThisDayResponse, OnThisDayYear, PersonMergeSuggestion,
    PersonMergeSuggestionsResponse, PersonSummary, RangeAssetsResponse, RbacScope, SearchHit,
    SearchRequest, SearchResponse, SmartAlbumView, SmartAlbumsResponse, TripSummary, TripsResponse,
    YearInReviewResponse, YearPerson,
};
use truongphoto_db::repo;

/// People whose average faces are at least this similar are suggested as the same person.
/// Below the automatic clustering threshold (0.55) on purpose: these are only suggestions.
const MERGE_SUGGESTION_MIN_SIMILARITY: f32 = 0.5;
const MAX_MERGE_SUGGESTIONS: usize = 60;
const MAX_DUPLICATE_GROUPS: usize = 1_000;
const MAX_ON_THIS_DAY_ITEMS_PER_YEAR: usize = 60;

/// Results reused while nothing in the library has been written (and for at most 10 minutes):
/// trips, year in review, duplicates and merge suggestions each scan the whole library.
const MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(600);

type MemoMap<T> = parking_lot::Mutex<HashMap<String, (u64, std::time::Instant, T)>>;

fn memo_get<T: Clone>(memo: &MemoMap<T>, key: &str, generation: u64) -> Option<T> {
    let map = memo.lock();
    let (generation_then, at, value) = map.get(key)?;
    (*generation_then == generation && at.elapsed() < MEMO_TTL).then(|| value.clone())
}

fn memo_put<T>(memo: &MemoMap<T>, key: String, generation: u64, value: T) {
    let mut map = memo.lock();
    if map.len() > 64 {
        map.clear();
    }
    map.insert(key, (generation, std::time::Instant::now(), value));
}

static SUGGESTIONS_MEMO: std::sync::LazyLock<MemoMap<PersonMergeSuggestionsResponse>> =
    std::sync::LazyLock::new(Default::default);
static DUPLICATES_MEMO: std::sync::LazyLock<MemoMap<DuplicatesResponse>> =
    std::sync::LazyLock::new(Default::default);
static TRIPS_MEMO: std::sync::LazyLock<MemoMap<TripsResponse>> =
    std::sync::LazyLock::new(Default::default);
static YEAR_MEMO: std::sync::LazyLock<MemoMap<YearInReviewResponse>> =
    std::sync::LazyLock::new(Default::default);

/// A duplicate group as `(asset ids, identical fingerprints, sharpness per asset)`.
type DuplicateGroupIds = (Vec<String>, bool, Vec<Option<f32>>);

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na <= 0.0 || nb <= 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Which of two people a merge should keep: a named person, otherwise the one with more faces.
fn keep_first(a: &PersonSummary, b: &PersonSummary) -> bool {
    match (a.name.is_some(), b.name.is_some()) {
        (true, false) => true,
        (false, true) => false,
        _ => a.face_count >= b.face_count,
    }
}

/// `GET /api/people/merge-suggestions` (RequireAdmin): pairs of people that look alike.
pub async fn list_merge_suggestions(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<PersonMergeSuggestionsResponse>, AppError> {
    let generation = state.db.write_generation();
    if let Some(hit) = memo_get(&SUGGESTIONS_MEMO, "admin", generation) {
        return Ok(Json(hit));
    }
    let (people, centroids, dismissed) = state
        .db
        .read(|conn| {
            let people = repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?;
            let centroids = repo::ai::list_person_centroids(conn)?;
            let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
            Ok((people, centroids, dismissed))
        })
        .await?;

    let items = tokio::task::spawn_blocking(move || {
        let by_id: HashMap<&str, &PersonSummary> =
            people.iter().map(|p| (p.id.as_str(), p)).collect();
        let vectors: Vec<(&PersonSummary, Vec<f32>)> = centroids
            .iter()
            .filter_map(|(pid, _, blob)| {
                let person = by_id.get(pid.as_str())?;
                Some((*person, decode_centroid_le(blob)?))
            })
            .collect();

        let mut pairs: Vec<(usize, usize, f32)> = Vec::new();
        for i in 0..vectors.len() {
            for j in i + 1..vectors.len() {
                let (a, b) = (vectors[i].0, vectors[j].0);
                // Two people the user already named differently are known to be different.
                if a.name.is_some() && b.name.is_some() && a.name != b.name {
                    continue;
                }
                let sim = cosine(&vectors[i].1, &vectors[j].1);
                if sim >= MERGE_SUGGESTION_MIN_SIMILARITY
                    && !repo::insights::is_dismissed_pair(&dismissed, &a.id, &b.id)
                {
                    pairs.push((i, j, sim));
                }
            }
        }
        pairs.sort_by(|x, y| y.2.total_cmp(&x.2));
        pairs
            .into_iter()
            .take(MAX_MERGE_SUGGESTIONS)
            .map(|(i, j, similarity)| {
                let (a, b) = (vectors[i].0, vectors[j].0);
                let (keep, merge) = if keep_first(a, b) { (a, b) } else { (b, a) };
                PersonMergeSuggestion {
                    keep: keep.clone(),
                    merge: merge.clone(),
                    similarity,
                }
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| AppError::internal(format!("Merge suggestion worker panicked: {e}")))?;

    let response = PersonMergeSuggestionsResponse { items };
    memo_put(
        &SUGGESTIONS_MEMO,
        "admin".to_string(),
        generation,
        response.clone(),
    );
    Ok(Json(response))
}

/// People whose average faces are at least this similar are merged automatically after face
/// clustering (and by "Merge obvious matches"). Different people essentially never score above
/// 0.6 on this library-scale check, while one person split into groups scores 0.75-0.95.
pub(crate) const AUTO_MERGE_MIN_SIMILARITY: f32 = 0.75;

/// Merges groups of unhidden people whose average faces are at least
/// [`AUTO_MERGE_MIN_SIMILARITY`] alike, skipping dismissed pairs and never merging two people
/// with different names. Returns how many people were merged away.
pub(crate) async fn auto_merge_people(state: &Arc<AppState>) -> Result<u64, AppError> {
    let (people, centroids, dismissed) = state
        .db
        .read(|conn| {
            let people = repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?;
            let centroids = repo::ai::list_person_centroids(conn)?;
            let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
            Ok((people, centroids, dismissed))
        })
        .await?;

    let plan: Vec<(String, Vec<String>)> = tokio::task::spawn_blocking(move || {
        let by_id: HashMap<&str, &PersonSummary> =
            people.iter().map(|p| (p.id.as_str(), p)).collect();
        let vectors: Vec<(&PersonSummary, Vec<f32>)> = centroids
            .iter()
            .filter_map(|(pid, _, blob)| {
                Some((*by_id.get(pid.as_str())?, decode_centroid_le(blob)?))
            })
            .collect();
        let mut parent: Vec<usize> = (0..vectors.len()).collect();
        fn find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        for i in 0..vectors.len() {
            for j in i + 1..vectors.len() {
                let (a, b) = (vectors[i].0, vectors[j].0);
                if a.name.is_some() && b.name.is_some() && a.name != b.name {
                    continue;
                }
                if repo::insights::is_dismissed_pair(&dismissed, &a.id, &b.id) {
                    continue;
                }
                if cosine(&vectors[i].1, &vectors[j].1) >= AUTO_MERGE_MIN_SIMILARITY {
                    let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                    if ri != rj {
                        parent[ri] = rj;
                    }
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..vectors.len() {
            let root = find(&mut parent, i);
            groups.entry(root).or_default().push(i);
        }
        groups
            .into_values()
            .filter(|g| g.len() > 1)
            .filter_map(|g| {
                let members: Vec<&PersonSummary> = g.iter().map(|&i| vectors[i].0).collect();
                let names: std::collections::HashSet<&str> =
                    members.iter().filter_map(|p| p.name.as_deref()).collect();
                // A chain through unnamed groups must not join two differently named people.
                if names.len() > 1 {
                    return None;
                }
                let target =
                    members
                        .iter()
                        .copied()
                        .reduce(|best, p| if keep_first(best, p) { best } else { p })?;
                let sources: Vec<String> = members
                    .iter()
                    .filter(|p| p.id != target.id)
                    .map(|p| p.id.clone())
                    .collect();
                Some((target.id.clone(), sources))
            })
            .collect()
    })
    .await
    .map_err(|e| AppError::internal(format!("People merge worker panicked: {e}")))?;

    if plan.is_empty() {
        return Ok(0);
    }
    let faces_idx = Arc::clone(state.ai.faces_index());
    let now_ms = Utc::now().timestamp_millis();
    let merged = state
        .db
        .write(move |conn| {
            let mut merged = 0u64;
            for (target, sources) in &plan {
                if repo::people::merge_people(conn, sources, target, now_ms)?.is_some() {
                    crate::routes::people::recompute_person_centroid(
                        conn, &faces_idx, target, now_ms,
                    )?;
                    merged += sources.len() as u64;
                }
            }
            Ok(merged)
        })
        .await?;
    if merged > 0 {
        tracing::info!(merged, "merged near-identical people automatically");
    }
    Ok(merged)
}

/// `POST /api/people/merge-suggestions/auto` (RequireAdmin): merge the obvious matches now.
pub async fn merge_obvious_people(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, AppError> {
    let people_merged = auto_merge_people(&state).await?;
    Ok(Json(serde_json::json!({ "people_merged": people_merged })))
}

/// `POST /api/people/merge-suggestions/dismiss` (RequireAdmin): "not the same person".
pub async fn dismiss_merge_suggestion(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<DismissPersonMergeRequest>,
) -> Result<StatusCode, AppError> {
    if req.person_a.trim().is_empty() || req.person_b.trim().is_empty() {
        return Err(AppError::validation("person_a and person_b are required."));
    }
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| {
            repo::insights::dismiss_person_merge(conn, &req.person_a, &req.person_b, now_ms)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/duplicates` (Authenticated + RbacContext): groups of photos that look the same.
pub async fn list_duplicates(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<DuplicatesResponse>, AppError> {
    let scope = rbac.scope;
    let generation = state.db.write_generation();
    let memo_key = format!("{scope:?}");
    if let Some(hit) = memo_get(&DUPLICATES_MEMO, &memo_key, generation) {
        return Ok(Json(hit));
    }
    let scope_for_load = scope.clone();
    let (candidates, dismissed, tier, vids) = state
        .db
        .read(move |conn| {
            let candidates = repo::insights::list_duplicate_candidates(conn, &scope)?;
            let dismissed = repo::insights::list_duplicate_dismissals(conn)?;
            let tier = repo::ai::get_ai_index_state(conn)?.active_vision_tier;
            let vids = repo::insights::list_photo_vision_vector_ids(conn, tier)?;
            Ok((candidates, dismissed, tier, vids))
        })
        .await?;
    // AI image embeddings confirm fingerprint matches and catch crops/edits; without an index
    // (AI analysis not run yet) grouping falls back to fingerprints alone.
    let index = state.ai.vision_index(tier).ok();

    let (groups, ids, total_groups) = tokio::task::spawn_blocking(move || {
        let cache: Vec<std::sync::OnceLock<Option<Vec<f32>>>> = (0..candidates.len())
            .map(|_| std::sync::OnceLock::new())
            .collect();
        let vector = |i: usize| -> Option<&Vec<f32>> {
            cache[i]
                .get_or_init(|| {
                    let index = index.as_ref()?;
                    let vid = *vids.get(&candidates[i].id)?;
                    index.flat().get_f32(vid).map(|v| l2_normalize(&v))
                })
                .as_ref()
        };
        let similarity = |a: usize, b: usize| -> Option<f32> {
            let (va, vb) = (vector(a)?, vector(b)?);
            Some(va.iter().zip(vb).map(|(x, y)| x * y).sum())
        };
        let mut groups = repo::insights::group_duplicates(&candidates, &dismissed, &similarity);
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
        let ids: Vec<String> = out.iter().flat_map(|(m, _, _)| m.clone()).collect();
        (out, ids, total_groups)
    })
    .await
    .map_err(|e| AppError::internal(format!("Duplicate finder worker panicked: {e}")))?;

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
    memo_put(&DUPLICATES_MEMO, memo_key, generation, response.clone());
    Ok(Json(response))
}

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
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| repo::insights::dismiss_duplicates(conn, &req.asset_ids, now_ms))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Query string for `GET /api/memories/on-this-day` (the viewer's local date).
#[derive(Debug, Deserialize)]
pub struct OnThisDayQuery {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

/// `GET /api/memories/on-this-day?year&month&day` (Authenticated + RbacContext).
pub async fn on_this_day(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(q): Query<OnThisDayQuery>,
) -> Result<Json<OnThisDayResponse>, AppError> {
    if !(1..=12).contains(&q.month) || !(1..=31).contains(&q.day) {
        return Err(AppError::validation("month must be 1-12 and day 1-31."));
    }
    let scope = rbac.scope;
    let (year, month, day) = (q.year, q.month, q.day);
    let rows = state
        .db
        .read(move |conn| repo::insights::list_on_this_day(conn, &scope, month, day, year))
        .await?;

    let mut years: Vec<OnThisDayYear> = Vec::new();
    for (photo_year, summary) in rows {
        if years.last().map(|y| y.year) != Some(photo_year) {
            years.push(OnThisDayYear {
                year: photo_year,
                years_ago: year - photo_year,
                total: 0,
                items: Vec::new(),
            });
        }
        if let Some(entry) = years.last_mut() {
            entry.total += 1;
            if entry.items.len() < MAX_ON_THIS_DAY_ITEMS_PER_YEAR {
                entry.items.push(summary);
            }
        }
    }
    years.sort_by(|a, b| b.year.cmp(&a.year));
    // Rows are ordered by capture time, so a year could appear twice only if local and UTC
    // years disagree around midnight; merge such neighbours.
    years.dedup_by(|later, earlier| {
        if later.year == earlier.year {
            earlier.total += later.total;
            earlier.items.append(&mut later.items);
            earlier.items.truncate(MAX_ON_THIS_DAY_ITEMS_PER_YEAR);
            true
        } else {
            false
        }
    });

    Ok(Json(OnThisDayResponse { month, day, years }))
}

// ---- Trips and year in review --------------------------------------------------------------

const MS_PER_DAY: i64 = 86_400_000;
const MAX_RANGE_ITEMS: usize = 5_000;
const MAX_HIGHLIGHTS: usize = 24;

/// A detected trip before its cover summary is loaded.
struct TripDraft {
    title: String,
    start_ms: i64,
    end_ms: i64,
    days: u32,
    total: u64,
    cover_id: String,
    start_local_year: i32,
}

fn local_year(local_ms: i64) -> i32 {
    use chrono::Datelike;
    chrono::DateTime::from_timestamp_millis(local_ms).map_or(1970, |d| d.year())
}

fn local_month0(local_ms: i64) -> usize {
    use chrono::Datelike;
    chrono::DateTime::from_timestamp_millis(local_ms).map_or(0, |d| d.month0() as usize)
}

/// The photo to show for a group: the sharpest favourite, else the sharpest, else the middle one.
fn pick_cover(moments: &[repo::insights::TileMoment]) -> Option<&repo::insights::TileMoment> {
    let score = |m: &&repo::insights::TileMoment| {
        (
            u8::from(m.is_favorite),
            u8::from(!m.is_video),
            m.sharpness.unwrap_or(-1.0),
        )
    };
    moments
        .iter()
        .filter(|m| m.sharpness.is_some() || m.is_favorite)
        .max_by(|a, b| {
            score(a)
                .partial_cmp(&score(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .or_else(|| moments.get(moments.len() / 2))
}

fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> Vec<(String, u64)> {
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for v in values {
        *counts.entry(v).or_insert(0) += 1;
    }
    let mut out: Vec<(String, u64)> = counts
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn draft_trips(moments: &[repo::insights::TileMoment]) -> Vec<TripDraft> {
    repo::insights::detect_events(moments)
        .into_iter()
        .filter_map(|range| {
            let group = &moments[range];
            let first = group.first()?;
            let last = group.last()?;
            let days: std::collections::HashSet<i64> = group
                .iter()
                .map(|m| m.local_ms.div_euclid(MS_PER_DAY))
                .collect();
            let place = most_common(group.iter().filter_map(|m| m.geo_city.as_deref()))
                .into_iter()
                .next()
                .map(|(name, _)| name);
            let title = place
                .or_else(|| {
                    repo::insights::event_folder_title(
                        group.iter().filter_map(|m| m.rel_path.as_deref()),
                    )
                })
                .unwrap_or_else(|| {
                    if days.len() > 1 {
                        "Trip".to_string()
                    } else {
                        "Day out".to_string()
                    }
                });
            Some(TripDraft {
                title,
                start_ms: first.capture_at_ms,
                end_ms: last.capture_at_ms,
                days: days.len() as u32,
                total: group.len() as u64,
                cover_id: pick_cover(group)?.id.clone(),
                start_local_year: local_year(first.local_ms),
            })
        })
        .collect()
}

async fn finish_trips(
    state: &Arc<AppState>,
    scope: RbacScope,
    drafts: Vec<TripDraft>,
) -> Result<Vec<TripSummary>, AppError> {
    let ids: Vec<String> = drafts.iter().map(|d| d.cover_id.clone()).collect();
    let covers = state
        .db
        .read(move |conn| repo::search::load_asset_summaries_by_ids(conn, &scope, &ids))
        .await?;
    let mut trips: Vec<TripSummary> = drafts
        .into_iter()
        .filter_map(|d| {
            covers.get(&d.cover_id).cloned().map(|cover| TripSummary {
                title: d.title,
                start_ms: d.start_ms,
                end_ms: d.end_ms,
                days: d.days,
                total: d.total,
                cover,
            })
        })
        .collect();
    trips.sort_by(|a, b| b.start_ms.cmp(&a.start_ms));
    Ok(trips)
}

/// `GET /api/memories/trips` (Authenticated + RbacContext): trips and days out, newest first.
pub async fn list_trips(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
) -> Result<Json<TripsResponse>, AppError> {
    let scope = rbac.scope;
    let generation = state.db.write_generation();
    let memo_key = format!("{scope:?}");
    if let Some(hit) = memo_get(&TRIPS_MEMO, &memo_key, generation) {
        return Ok(Json(hit));
    }
    let scope_load = scope.clone();
    let moments = state
        .db
        .read(move |conn| repo::insights::list_tile_moments(conn, &scope))
        .await?;
    let drafts = tokio::task::spawn_blocking(move || draft_trips(&moments))
        .await
        .map_err(|e| AppError::internal(format!("Trips worker panicked: {e}")))?;
    let trips = finish_trips(&state, scope_load, drafts).await?;
    let response = TripsResponse { trips };
    memo_put(&TRIPS_MEMO, memo_key, generation, response.clone());
    Ok(Json(response))
}

/// Query string for `GET /api/memories/range`.
#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// `GET /api/memories/range?start_ms&end_ms` (Authenticated + RbacContext): a trip's photos.
pub async fn list_range(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<RangeAssetsResponse>, AppError> {
    if q.end_ms < q.start_ms {
        return Err(AppError::validation("end_ms must not be before start_ms."));
    }
    let scope = rbac.scope;
    let items = state
        .db
        .read(move |conn| {
            repo::insights::list_tiles_in_range(conn, &scope, q.start_ms, q.end_ms, MAX_RANGE_ITEMS)
        })
        .await?;
    Ok(Json(RangeAssetsResponse { items }))
}

/// Query string for `GET /api/memories/year-in-review`.
#[derive(Debug, Deserialize, Default)]
pub struct YearQuery {
    pub year: Option<i32>,
}

/// `GET /api/memories/year-in-review?year` (Authenticated + RbacContext). Defaults to the most
/// recent year with photos.
pub async fn year_in_review(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    Query(q): Query<YearQuery>,
) -> Result<Json<YearInReviewResponse>, AppError> {
    let scope = rbac.scope;
    let generation = state.db.write_generation();
    let memo_key = format!("{scope:?}|{:?}", q.year);
    if let Some(hit) = memo_get(&YEAR_MEMO, &memo_key, generation) {
        return Ok(Json(hit));
    }
    let scope_moments = scope.clone();
    let moments = state
        .db
        .read(move |conn| repo::insights::list_tile_moments(conn, &scope_moments))
        .await?;

    let mut years: Vec<i32> = moments.iter().map(|m| local_year(m.local_ms)).collect();
    years.sort_unstable_by(|a, b| b.cmp(a));
    years.dedup();
    let Some(year) = q.year.or_else(|| years.first().copied()) else {
        return Ok(Json(YearInReviewResponse::default()));
    };

    struct YearStats {
        photos: u64,
        videos: u64,
        months: Vec<u64>,
        cameras: Vec<(String, u64)>,
        places: Vec<(String, u64)>,
        highlight_ids: Vec<String>,
        trip_drafts: Vec<TripDraft>,
        range: Option<(i64, i64)>,
    }
    let stats = tokio::task::spawn_blocking(move || {
        let in_year: Vec<repo::insights::TileMoment> = moments
            .iter()
            .filter(|m| local_year(m.local_ms) == year)
            .cloned()
            .collect();
        let mut months = vec![0u64; 12];
        for m in &in_year {
            months[local_month0(m.local_ms)] += 1;
        }
        let videos = in_year.iter().filter(|m| m.is_video).count() as u64;
        let cameras = most_common(in_year.iter().filter_map(|m| m.camera_model.as_deref()));
        let places = most_common(
            in_year
                .iter()
                .filter_map(|m| m.geo_city.as_deref().or(m.geo_country.as_deref())),
        );

        // Highlights: favourites first, then the two sharpest photos of each month.
        let mut highlight_ids: Vec<String> = Vec::new();
        let mut favs: Vec<&repo::insights::TileMoment> =
            in_year.iter().filter(|m| m.is_favorite).collect();
        favs.sort_by(|a, b| {
            b.sharpness
                .unwrap_or(0.0)
                .partial_cmp(&a.sharpness.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        highlight_ids.extend(favs.iter().take(MAX_HIGHLIGHTS / 2).map(|m| m.id.clone()));
        for month in 0..12 {
            let mut in_month: Vec<&repo::insights::TileMoment> = in_year
                .iter()
                .filter(|m| !m.is_video && local_month0(m.local_ms) == month)
                .filter(|m| m.sharpness.is_some())
                .collect();
            in_month.sort_by(|a, b| {
                b.sharpness
                    .partial_cmp(&a.sharpness)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for m in in_month.into_iter().take(2) {
                if highlight_ids.len() < MAX_HIGHLIGHTS && !highlight_ids.contains(&m.id) {
                    highlight_ids.push(m.id.clone());
                }
            }
        }
        let trip_drafts: Vec<TripDraft> = draft_trips(&moments)
            .into_iter()
            .filter(|t| t.start_local_year == year)
            .collect();
        let range = in_year
            .first()
            .zip(in_year.last())
            .map(|(a, b)| (a.capture_at_ms, b.capture_at_ms));
        YearStats {
            photos: in_year.len() as u64 - videos,
            videos,
            months,
            cameras,
            places,
            highlight_ids,
            trip_drafts,
            range,
        }
    })
    .await
    .map_err(|e| AppError::internal(format!("Year in review worker panicked: {e}")))?;

    let scope_people = scope.clone();
    let scope_hl = scope.clone();
    let highlight_ids = stats.highlight_ids.clone();
    let range = stats.range;
    let (top_people, highlights) = state
        .db
        .read(move |conn| {
            let mut top_people = Vec::new();
            if let Some((start, end)) = range {
                let counts =
                    repo::insights::top_people_in_range(conn, &scope_people, start, end, 8)?;
                let people: HashMap<String, PersonSummary> =
                    repo::people::list_people_filtered(conn, &scope_people, false)?
                        .into_iter()
                        .map(|p| (p.id.clone(), p))
                        .collect();
                for (pid, photos) in counts {
                    if let Some(person) = people.get(&pid) {
                        top_people.push(YearPerson {
                            person: person.clone(),
                            photos,
                        });
                    }
                }
            }
            let mut map =
                repo::search::load_asset_summaries_by_ids(conn, &scope_hl, &highlight_ids)?;
            let mut highlights: Vec<_> = highlight_ids
                .iter()
                .filter_map(|id| map.remove(id))
                .collect();
            highlights.sort_by(|a, b| a.capture_at_ms.cmp(&b.capture_at_ms));
            Ok((top_people, highlights))
        })
        .await?;
    let trips = finish_trips(&state, scope, stats.trip_drafts).await?;
    let named = |v: Vec<(String, u64)>| {
        v.into_iter()
            .take(5)
            .map(|(name, count)| NamedCount { name, count })
            .collect::<Vec<_>>()
    };

    let response = YearInReviewResponse {
        year,
        years,
        photos: stats.photos,
        videos: stats.videos,
        months: stats.months,
        top_people,
        top_cameras: named(stats.cameras),
        top_places: named(stats.places),
        trips,
        highlights,
    };
    memo_put(&YEAR_MEMO, memo_key, generation, response.clone());
    Ok(Json(response))
}

// ---- "Is this also …?", blurry cleanup, smart albums -----------------------------------------

/// Unnamed groups at least this similar to a named person are offered as "is this also …?".
const LOOKALIKE_MIN_SIMILARITY: f32 = 0.42;
const MAX_LOOKALIKES: usize = 24;
/// Photos scoring below this are listed as possibly blurry (about 1% of a typical library).
const BLURRY_MAX_SHARPNESS: f32 = 40.0;
const MAX_BLURRY: usize = 500;

/// `GET /api/people/{id}/lookalikes` (RequireAdmin): groups that may be the same person.
pub async fn person_lookalikes(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(person_id): AxumPath<String>,
) -> Result<Json<PersonMergeSuggestionsResponse>, AppError> {
    let (people, centroids, dismissed) = state
        .db
        .read(|conn| {
            let people = repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?;
            let centroids = repo::ai::list_person_centroids(conn)?;
            let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
            Ok((people, centroids, dismissed))
        })
        .await?;
    let items = tokio::task::spawn_blocking(move || {
        let by_id: HashMap<&str, &PersonSummary> =
            people.iter().map(|p| (p.id.as_str(), p)).collect();
        let Some(target) = by_id.get(person_id.as_str()).copied() else {
            return Vec::new();
        };
        let vectors: HashMap<&str, Vec<f32>> = centroids
            .iter()
            .filter_map(|(pid, _, blob)| Some((pid.as_str(), decode_centroid_le(blob)?)))
            .collect();
        let Some(target_vec) = vectors.get(person_id.as_str()) else {
            return Vec::new();
        };
        let mut out: Vec<PersonMergeSuggestion> = people
            .iter()
            .filter(|p| p.id != target.id)
            .filter(|p| p.name.is_none() || p.name == target.name)
            .filter(|p| !repo::insights::is_dismissed_pair(&dismissed, &target.id, &p.id))
            .filter_map(|p| {
                let similarity = cosine(target_vec, vectors.get(p.id.as_str())?);
                (similarity >= LOOKALIKE_MIN_SIMILARITY).then(|| PersonMergeSuggestion {
                    keep: target.clone(),
                    merge: p.clone(),
                    similarity,
                })
            })
            .collect();
        out.sort_by(|a, b| b.similarity.total_cmp(&a.similarity));
        out.truncate(MAX_LOOKALIKES);
        out
    })
    .await
    .map_err(|e| AppError::internal(format!("Lookalike worker panicked: {e}")))?;
    Ok(Json(PersonMergeSuggestionsResponse { items }))
}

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
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| repo::insights::keep_blurry_photos(conn, &req.asset_ids, now_ms))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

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
