//! People merge suggestions, the duplicate finder, and "On this day" memories.

use crate::error::{ApiJson, AppError};
use crate::extractors::{RbacContext, RequireAdmin};
use crate::state::AppState;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_ai::decode_centroid_le;
use truongphoto_core::{
    DismissDuplicatesRequest, DismissPersonMergeRequest, DuplicateGroup, DuplicatesResponse,
    OnThisDayResponse, OnThisDayYear, PersonMergeSuggestion, PersonMergeSuggestionsResponse,
    PersonSummary, RbacScope,
};
use truongphoto_db::repo;

/// People whose average faces are at least this similar are suggested as the same person.
/// Below the automatic clustering threshold (0.55) on purpose: these are only suggestions.
const MERGE_SUGGESTION_MIN_SIMILARITY: f32 = 0.5;
const MAX_MERGE_SUGGESTIONS: usize = 60;
const MAX_DUPLICATE_GROUPS: usize = 1_000;
const MAX_ON_THIS_DAY_ITEMS_PER_YEAR: usize = 60;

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

    Ok(Json(PersonMergeSuggestionsResponse { items }))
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
    let scope_for_load = scope.clone();
    let (candidates, dismissed) = state
        .db
        .read(move |conn| {
            let candidates = repo::insights::list_duplicate_candidates(conn, &scope)?;
            let dismissed = repo::insights::list_duplicate_dismissals(conn)?;
            Ok((candidates, dismissed))
        })
        .await?;

    let (groups, ids, total_groups) = tokio::task::spawn_blocking(move || {
        let mut groups = repo::insights::group_duplicates(&candidates, &dismissed);
        let total_groups = groups.len() as u64;
        groups.truncate(MAX_DUPLICATE_GROUPS);
        let groups: Vec<(Vec<String>, bool)> = groups
            .into_iter()
            .map(|(members, identical)| {
                (
                    members
                        .into_iter()
                        .map(|i| candidates[i].id.clone())
                        .collect(),
                    identical,
                )
            })
            .collect();
        let ids: Vec<String> = groups.iter().flat_map(|(m, _)| m.clone()).collect();
        (groups, ids, total_groups)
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
        .filter_map(|(members, identical)| {
            let items: Vec<_> = members.iter().filter_map(|id| by_id.remove(id)).collect();
            (items.len() > 1).then(|| {
                total_assets += items.len() as u64;
                DuplicateGroup { items, identical }
            })
        })
        .collect();

    Ok(Json(DuplicatesResponse {
        groups,
        total_assets,
        total_groups,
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
