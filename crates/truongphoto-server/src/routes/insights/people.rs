//! People: merge suggestions, automatic merging of near-identical people, "Is this also …?".

use super::{cosine, keep_first, memo_get, memo_put, MemoMap};
use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use truongphoto_ai::decode_centroid_le;
use truongphoto_core::{
    DismissPersonMergeRequest, PersonMergeSuggestion, PersonMergeSuggestionsResponse,
    PersonSummary, RbacScope,
};
use truongphoto_db::repo;

/// People whose average faces are at least this similar are suggested as the same person.
/// Below the automatic clustering threshold (0.55) on purpose: these are only suggestions.
const MERGE_SUGGESTION_MIN_SIMILARITY: f32 = 0.5;

const MAX_MERGE_SUGGESTIONS: usize = 60;

static SUGGESTIONS_MEMO: std::sync::LazyLock<MemoMap<PersonMergeSuggestionsResponse>> =
    std::sync::LazyLock::new(Default::default);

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
        plan_auto_merges(&vectors, &dismissed)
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

/// Plans automatic merges with complete linkage: people join one group only when *every* pair in
/// the group is at least [`AUTO_MERGE_MIN_SIMILARITY`] alike, no pair in it was dismissed as
/// "not the same", and the group holds at most one name. A chain of look-alikes (A~C, C~B) never
/// merges A and B on its own. Returns `(target, sources)` per group.
fn plan_auto_merges(
    vectors: &[(&PersonSummary, Vec<f32>)],
    dismissed: &std::collections::HashSet<(String, String)>,
) -> Vec<(String, Vec<String>)> {
    let mut pairs: Vec<(usize, usize, f32)> = Vec::new();
    for i in 0..vectors.len() {
        for j in i + 1..vectors.len() {
            let sim = cosine(&vectors[i].1, &vectors[j].1);
            if sim >= AUTO_MERGE_MIN_SIMILARITY {
                pairs.push((i, j, sim));
            }
        }
    }
    // Strongest matches first, so groups grow around the clearest pairs.
    pairs.sort_by(|a, b| b.2.total_cmp(&a.2));

    let mut group_of: Vec<usize> = (0..vectors.len()).collect();
    let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
    let compatible = |a: usize, b: usize| {
        let (pa, pb) = (vectors[a].0, vectors[b].0);
        let names_ok = !(pa.name.is_some() && pb.name.is_some() && pa.name != pb.name);
        names_ok
            && !repo::insights::is_dismissed_pair(dismissed, &pa.id, &pb.id)
            && cosine(&vectors[a].1, &vectors[b].1) >= AUTO_MERGE_MIN_SIMILARITY
    };
    for (i, j, _) in pairs {
        let (gi, gj) = (group_of[i], group_of[j]);
        if gi == gj {
            continue;
        }
        let left = members.get(&gi).cloned().unwrap_or_else(|| vec![i]);
        let right = members.get(&gj).cloned().unwrap_or_else(|| vec![j]);
        if !left
            .iter()
            .all(|&a| right.iter().all(|&b| compatible(a, b)))
        {
            continue;
        }
        let mut joined = left;
        joined.extend(right.iter().copied());
        for &m in &joined {
            group_of[m] = gi;
        }
        members.remove(&gj);
        members.insert(gi, joined);
    }

    members
        .into_values()
        .filter(|g| g.len() > 1)
        .filter_map(|g| {
            let people: Vec<&PersonSummary> = g.iter().map(|&i| vectors[i].0).collect();
            let target =
                people
                    .iter()
                    .copied()
                    .reduce(|best, p| if keep_first(best, p) { best } else { p })?;
            let sources = people
                .iter()
                .filter(|p| p.id != target.id)
                .map(|p| p.id.clone())
                .collect();
            Some((target.id.clone(), sources))
        })
        .collect()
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

/// Unnamed groups at least this similar to a named person are offered as "is this also …?".
const LOOKALIKE_MIN_SIMILARITY: f32 = 0.42;

const MAX_LOOKALIKES: usize = 24;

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

#[cfg(test)]
mod auto_merge_tests {
    use super::*;

    fn person(id: &str, name: Option<&str>, faces: u64) -> PersonSummary {
        PersonSummary {
            id: id.to_string(),
            name: name.map(str::to_string),
            is_hidden: false,
            is_pinned: false,
            cover_face_id: None,
            face_count: faces,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    /// Unit vector at `deg` degrees in the plane (cosine of two = cos of the angle between).
    fn at(deg: f32) -> Vec<f32> {
        let r = deg.to_radians();
        vec![r.cos(), r.sin()]
    }

    #[test]
    fn chains_and_dismissed_pairs_never_merge() {
        let (a, b, c) = (
            person("a", None, 10),
            person("b", None, 9),
            person("c", None, 3),
        );
        // A-C and C-B are ~0.8 alike (37 degrees apart) but A-B only ~0.3 (74 degrees).
        let vectors = vec![(&a, at(0.0)), (&b, at(74.0)), (&c, at(37.0))];
        let plan = plan_auto_merges(&vectors, &Default::default());
        assert_eq!(plan.len(), 1, "{plan:?}");
        let (target, sources) = &plan[0];
        let mut all: Vec<&str> = sources.iter().map(String::as_str).collect();
        all.push(target);
        all.sort_unstable();
        assert!(all == ["a", "c"] || all == ["b", "c"], "{all:?}");

        // Two near-identical groups the user said are different stay apart.
        let (d, e) = (person("d", None, 5), person("e", None, 5));
        let close = vec![(&d, at(0.0)), (&e, at(5.0))];
        let mut dismissed = std::collections::HashSet::new();
        dismissed.insert(("d".to_string(), "e".to_string()));
        assert!(plan_auto_merges(&close, &dismissed).is_empty());
        assert_eq!(plan_auto_merges(&close, &Default::default()).len(), 1);

        // Differently named people never merge, even when identical.
        let (f, g) = (person("f", Some("Ann"), 5), person("g", Some("Bea"), 5));
        assert!(plan_auto_merges(&[(&f, at(0.0)), (&g, at(0.0))], &Default::default()).is_empty());
    }
}
