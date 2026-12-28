//! People: merge suggestions, automatic merging of people who are clearly the same person, and
//! "Is this also …?".

use super::keep_first;
use crate::ai::resources::Sensitivity;
use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use truongphoto_ai::vector::flat_store::dot_f32 as dot;
use truongphoto_ai::{decode_centroid_le, l2_normalize, HybridVectorIndex};
use truongphoto_core::{
    DismissPersonMergeRequest, PersonMergeSuggestion, PersonMergeSuggestionsResponse,
    PersonSummary, RbacScope,
};
use truongphoto_db::repo::{self, people::name_key};

/// Reuse the visible sort order between sections and pages. Keep search,
/// hidden profiles and low-memory requests on the direct SQL path.
pub(crate) async fn ordered_people_page(
    state: &AppState,
    scope: RbacScope,
    section: String,
    query: String,
    limit: usize,
    after: Option<repo::people::PeopleAfter>,
) -> Result<repo::people::PeoplePage, AppError> {
    use repo::people::{people_page, PeopleOrder};
    use std::sync::atomic::Ordering::Acquire;
    if state.resources.constrained() || !PeopleOrder::supports(&section, &query) {
        return Ok(state
            .db
            .read(move |db| people_page(db, &scope, &section, &query, limit, after))
            .await?);
    }

    let memo = &state.resources.insights.people_order;
    // Avoid doing the same cold scan on multiple reader connections. A hit
    // only needs to read the visible page and can run concurrently.
    let generation = state.db.people_generation();
    let cached = memo.get(&scope, generation);
    let _building = if cached.is_none() {
        Some(memo.building.lock().await)
    } else {
        None
    };
    let epoch = state.resources.release_epoch.load(Acquire);
    let generation = if cached.is_some() {
        generation
    } else {
        state.db.people_generation()
    };
    let cached = cached.or_else(|| memo.get(&scope, generation));
    let build = cached.is_none();
    let db_version = state.db.clone();
    let key = scope.clone();
    let (page, order) = state
        .db
        .read(move |db| {
            // Counts, covers and names for the first page share a read snapshot.
            let tx = db.unchecked_transaction()?;
            let index = if generation != db_version.people_generation() {
                None
            } else if let Some(index) = cached {
                Some(index)
            } else {
                PeopleOrder::load(&tx, &scope)?.map(Arc::new)
            };
            let page = match &index {
                Some(index) => index.page(&tx, &scope, &section, limit, after)?,
                None => people_page(&tx, &scope, &section, &query, limit, after)?,
            };
            tx.commit()?;
            Ok((page, index))
        })
        .await?;
    if build
        && !state.resources.constrained()
        && generation == state.db.people_generation()
        && epoch == state.resources.release_epoch.load(Acquire)
    {
        if let Some(order) = order {
            memo.put(key, generation, &order);
        }
    }
    Ok(page)
}

/// People whose average faces are at least this similar may be suggested as the same person.
const MERGE_SUGGESTION_MIN_SIMILARITY: f32 = 0.5;
/// Below this share of the smaller group's faces pointing at the other person, a pair is only
/// suggested when the average faces are very alike (most of its faces belong to someone else,
/// so asking would mostly be noise).
const SUGGESTION_MIN_CONFIDENCE: f32 = 0.5;
// Two shots in one stack have only one independent vote. Show strong
// look-alikes for human review without treating them as automatic matches.
const SUGGESTION_ALWAYS_SIMILARITY: f32 = 0.55;
const MAX_MERGE_SUGGESTIONS: usize = 400;
/// At this scale a bounded parallel scan of normalized 512D rows is faster
/// than building a temporary graph. Larger collections retain the index.
const EXACT_REVIEW_LIMIT: usize = truongphoto_ai::clustering::EXACT_FACE_LIMIT;

/// No centroid alone can authorize a merge. Even the broadest preset
/// requires three distinct, unambiguous sample votes.
fn thresholds(sensitivity: Sensitivity) -> (f32, f32, u32) {
    match sensitivity {
        Sensitivity::Conservative => (0.70, 0.85, 4),
        Sensitivity::Balanced => (0.63, 0.75, 3),
        Sensitivity::Aggressive => (0.58, 0.67, 3),
    }
}
/// Merging changes average faces, which can make further matches clear: repeat up to this often.
const AUTO_MERGE_MAX_ROUNDS: usize = 4;

/// Faces sampled per person to see which other person each face is closest to.
const AGREEMENT_SAMPLE_FACES: usize = 24;
/// A face only counts towards another person when at least this similar to them.
const AGREEMENT_MIN_FACE_SIMILARITY: f32 = 0.45;
const AGREEMENT_MARGIN: f32 = 0.04;
/// People this far from a group's average face can't be any of its faces' closest match.
const AGREEMENT_COMPETITOR_SIMILARITY: f32 = 0.35;

fn curated(person: &PersonSummary) -> bool {
    person.is_pinned || person.name.as_deref().is_some_and(|n| !n.trim().is_empty())
}

type Pair = (usize, usize, f32);
const PAIR_ROWS: usize = 64;

fn strongest(a: &Pair, b: &Pair) -> std::cmp::Ordering {
    b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1))
}

fn rank_pairs(pairs: &mut Vec<Pair>) {
    pairs.sort_unstable_by(strongest);
    pairs.dedup_by_key(|p| (p.0, p.1));
}

/// Everything the people matchers need, read once: unhidden people with an average face, a
/// sample of each person's faces, who appears together in photos, and "not the same" answers.
#[derive(Default)]
struct PeopleGraph {
    neighbors: std::sync::OnceLock<Option<truongphoto_ai::clustering::FaceNeighbors>>,
    people: Vec<PersonSummary>,
    /// Unit-length average faces, aligned with `people`.
    centroids: Vec<Vec<f32>>,
    /// Sampled face vector ids per person, aligned with `people`.
    samples: Vec<Vec<u32>>,
    photos: Vec<repo::people::ProfilePhotos>,
    dismissed: HashSet<(String, String)>,
}

impl PeopleGraph {
    async fn load(state: &AppState) -> Result<Self, AppError> {
        state
            .db
            .read(|conn| {
                let snapshot = conn.unchecked_transaction()?;
                Self::from_db(&snapshot)
            })
            .await
            .map_err(AppError::from)
    }

    fn from_db(conn: &truongphoto_db::rusqlite::Connection) -> truongphoto_db::DbResult<Self> {
        // A library without two average faces cannot have a candidate
        // pair. Do not scan all photos for samples and co-appearances.
        let centroids = repo::ai::list_person_centroids(conn)?;
        if centroids.len() < 2 {
            return Ok(Self::default());
        }
        let people = repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?;
        if people.len() < 2 {
            return Ok(Self::default());
        }
        let samples = repo::people::sample_face_vector_ids_by_person(conn, AGREEMENT_SAMPLE_FACES)?;
        let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
        let mut photos = repo::people::merge_veto_photos(conn)?;
        let mut by_id: HashMap<String, PersonSummary> =
            people.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut graph = PeopleGraph {
            neighbors: Default::default(),
            people: Vec::new(),
            centroids: Vec::new(),
            samples: Vec::new(),
            photos: Vec::new(),
            dismissed,
        };
        let mut samples = samples;
        for (pid, _, blob) in centroids {
            let Some(vec) = decode_centroid_le(&blob).filter(|v| !v.is_empty()) else {
                continue;
            };
            let Some(person) = by_id.remove(&pid) else {
                continue;
            };
            graph.photos.push(photos.remove(&pid).unwrap_or_default());
            graph.samples.push(samples.remove(&pid).unwrap_or_default());
            graph.centroids.push(l2_normalize(&vec));
            graph.people.push(person);
        }
        Ok(graph)
    }

    fn sim(&self, a: usize, b: usize) -> f32 {
        dot(&self.centroids[a], &self.centroids[b])
    }

    fn seen_together(&self, a: usize, b: usize) -> bool {
        !self.photos[a].assets.is_disjoint(&self.photos[b].assets)
    }

    /// Two people the user named differently, or said are different, are never the same.
    fn may_be_same(&self, a: usize, b: usize) -> bool {
        let (pa, pb) = (&self.people[a], &self.people[b]);
        if let (Some(a), Some(b)) = (pa.name.as_deref(), pb.name.as_deref()) {
            if !a.trim().is_empty()
                && !b.trim().is_empty()
                && name_key(Some(a)) != name_key(Some(b))
            {
                return false;
            }
        }
        self.dismissed.is_empty()
            || !repo::insights::is_dismissed_pair(&self.dismissed, &pa.id, &pb.id)
    }

    fn neighbors(&self, i: usize) -> Option<Vec<usize>> {
        // Opening a single profile must not build an all-library HNSW index.
        self.neighbors
            .get()?
            .as_ref()?
            .candidates(&self.centroids[i])
    }

    /// Bound transient pairs by a page of rows. A dense collection of lookalikes
    /// can otherwise create millions of candidate tuples before ranking begins.
    fn visit_pairs(
        &self,
        min: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
        mut visit: impl FnMut(Vec<Pair>) -> Option<()>,
    ) -> Option<()> {
        use rayon::prelude::*;
        if cancelled() {
            return None;
        }
        if self.neighbors.get().is_none() {
            if let Some(scan) = truongphoto_ai::clustering::FaceComparisons::new(
                self.centroids.iter().map(Vec::as_slice),
            ) {
                // Four 128-row blocks keep the bounded pool busy. Hand
                // smaller batches to the ranking and vote logic so even
                // dense lookalikes never produce a full in-memory pair list.
                for start in (0..self.people.len()).step_by(512) {
                    let end = (start + 512).min(self.people.len());
                    let rows = scan.nearest_until(
                        start..end,
                        min,
                        MAX_MERGE_SUGGESTIONS,
                        true,
                        |a, b| !self.seen_together(a, b) && self.may_be_same(a, b),
                        cancelled,
                    )?;
                    for (offset, chunk) in rows.chunks(PAIR_ROWS).enumerate() {
                        let base = start + offset * PAIR_ROWS;
                        let pairs: Vec<_> = chunk
                            .iter()
                            .enumerate()
                            .flat_map(|(i, row)| {
                                row.iter().map(move |&(j, sim)| (base + i, j, sim))
                            })
                            .collect();
                        if !pairs.is_empty() {
                            visit(pairs)?;
                        }
                    }
                }
                return (!cancelled()).then_some(());
            }
        }
        if self.people.len() > EXACT_REVIEW_LIMIT && self.neighbors.get().is_none() {
            let index = truongphoto_ai::clustering::FaceNeighbors::new_until(
                self.centroids.iter().map(Vec::as_slice),
                cancelled,
            )?;
            let _ = self.neighbors.set(Some(index));
        }
        for start in (0..self.people.len()).step_by(PAIR_ROWS) {
            let end = (start + PAIR_ROWS).min(self.people.len());
            let rows = truongphoto_ai::bounded_compute(|| {
                (start..end)
                    .into_par_iter()
                    .map(|i| {
                        if cancelled() {
                            return None;
                        }
                        let compare = |j: usize| {
                            let (a, b) = (i.min(j), i.max(j));
                            let score = self.sim(a, b);
                            (i != j
                                && score >= min
                                && !self.seen_together(a, b)
                                && self.may_be_same(a, b))
                            .then_some((a, b, score))
                        };
                        let mut row: Vec<_> = match self.neighbors(i) {
                            Some(ids) => ids.into_iter().filter_map(compare).collect(),
                            None => (i + 1..self.people.len()).filter_map(compare).collect(),
                        };
                        if row.len() > MAX_MERGE_SUGGESTIONS {
                            row.select_nth_unstable_by(MAX_MERGE_SUGGESTIONS, strongest);
                            row.truncate(MAX_MERGE_SUGGESTIONS);
                        }
                        Some(row)
                    })
                    .collect::<Option<Vec<_>>>()
            })?;
            if cancelled() {
                return None;
            }
            let pairs: Vec<Pair> = rows.into_iter().flatten().collect();
            if !pairs.is_empty() {
                visit(pairs)?;
            }
        }
        (!cancelled()).then_some(())
    }

    /// For each sampled face of person `a`, the other person it is closest to (when at least
    /// [`AGREEMENT_MIN_FACE_SIMILARITY`] alike). Returns `(person -> faces, faces read)`.
    fn closest_people(&self, a: usize, faces: &HybridVectorIndex) -> (HashMap<usize, u32>, u32) {
        // The exact path can consider thousands of people. Only allocate
        // room for the few who could compete for an actual vote.
        let competes = |&j: &usize| j != a && self.sim(a, j) >= AGREEMENT_COMPETITOR_SIMILARITY;
        let competitors: Vec<usize> = match self.neighbors(a) {
            Some(ids) => ids.into_iter().filter(competes).collect(),
            None => (0..self.people.len()).filter(competes).collect(),
        };
        let mut counts: HashMap<usize, u32> = HashMap::new();
        let mut read = 0u32;
        for &vid in &self.samples[a] {
            if !faces.has_embedding(vid) {
                continue;
            }
            let Some(face) = faces.flat().get_f32(vid) else {
                continue;
            };
            let face = l2_normalize(&face);
            read += 1;
            let mut best = None;
            let mut runner_up = 0.0_f32;
            for &j in &competitors {
                let sim = dot(&face, &self.centroids[j]);
                if best.is_none_or(|(_, s)| sim > s) {
                    runner_up = best.map_or(0., |(_, s)| s);
                    best = Some((j, sim));
                } else {
                    runner_up = runner_up.max(sim);
                }
            }
            if let Some((j, s)) = best {
                if s >= AGREEMENT_MIN_FACE_SIMILARITY && s - runner_up >= AGREEMENT_MARGIN {
                    *counts.entry(j).or_insert(0) += 1;
                }
            }
        }
        (counts, read)
    }
}

/// Lazily computed "share of `from`'s faces closest to `to`", cached per person.
struct Agreement<'a> {
    graph: &'a PeopleGraph,
    faces: &'a HybridVectorIndex,
    cache: HashMap<usize, (HashMap<usize, u32>, u32)>,
}

impl<'a> Agreement<'a> {
    fn new(graph: &'a PeopleGraph, faces: &'a HybridVectorIndex) -> Self {
        Self {
            graph,
            faces,
            cache: HashMap::new(),
        }
    }

    /// Agreement measured from the smaller of the two people towards the larger.
    fn between(&mut self, a: usize, b: usize) -> f32 {
        let (from, to) = if self.graph.people[a].face_count <= self.graph.people[b].face_count {
            (a, b)
        } else {
            (b, a)
        };
        self.towards(from, to, 2)
    }

    fn towards(&mut self, from: usize, to: usize, min_votes: u32) -> f32 {
        let (graph, faces) = (self.graph, self.faces);
        let (counts, read) = self
            .cache
            .entry(from)
            .or_insert_with(|| graph.closest_people(from, faces));
        if *read < min_votes || counts.get(&to).copied().unwrap_or(0) < min_votes {
            0.0
        } else {
            counts.get(&to).copied().unwrap_or(0) as f32 / *read as f32
        }
    }
}

#[derive(serde::Deserialize)]
pub struct SuggestionQuery {
    #[serde(default)]
    pub cached_only: bool,
    #[serde(default)]
    pub count_only: bool,
}

#[cfg(test)]
fn review_candidates(graph: &PeopleGraph, faces: &HybridVectorIndex) -> Vec<PersonMergeSuggestion> {
    review_candidates_until(graph, faces, &|| false).unwrap()
}

fn review_candidates_until(
    graph: &PeopleGraph,
    faces: &HybridVectorIndex,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<PersonMergeSuggestion>> {
    let mut agreement = Agreement::new(graph, faces);
    let mut best = Vec::new();
    graph.visit_pairs(MERGE_SUGGESTION_MIN_SIMILARITY, cancelled, |mut batch| {
        batch.append(&mut best);
        rank_pairs(&mut batch);
        // Keep the best eligible pairs, not just the closest centroids.
        // A weaker comparison can still be supported by independent photos.
        for (i, j, sim) in batch {
            if cancelled() {
                return None;
            }
            if sim >= SUGGESTION_ALWAYS_SIMILARITY
                || agreement.between(i, j) >= SUGGESTION_MIN_CONFIDENCE
            {
                best.push((i, j, sim));
                if best.len() == MAX_MERGE_SUGGESTIONS {
                    break;
                }
            }
        }
        Some(())
    })?;
    let mut out = Vec::with_capacity(best.len());
    for (i, j, similarity) in best {
        if cancelled() {
            return None;
        }
        let (a, b) = (&graph.people[i], &graph.people[j]);
        let (keep, merge) = if keep_first(a, b) { (a, b) } else { (b, a) };
        out.push(PersonMergeSuggestion {
            keep: keep.clone(),
            merge: merge.clone(),
            similarity,
            confidence: agreement.between(i, j),
        });
    }
    Some(out)
}

// Pair order is strongest first. This mirrors the review cards: an identity
// shown as a match cannot also be a card owner in this round.
fn suggested_cards(pairs: &[PersonMergeSuggestion]) -> usize {
    let mut owners = HashSet::new();
    let mut placed = HashSet::new();
    for pair in pairs {
        let keep = pair.keep.id.as_str();
        let candidate = pair.merge.id.as_str();
        if keep == candidate
            || placed.contains(keep)
            || owners.contains(candidate)
            || !placed.insert(candidate)
        {
            continue;
        }
        owners.insert(keep);
    }
    owners.len()
}

/// `GET /api/people/merge-suggestions` (RequireAdmin): people who may be the same person.
pub async fn list_merge_suggestions(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<SuggestionQuery>,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse;
    let memo = &state.resources.insights.suggestions;
    if query.count_only {
        let count = memo
            .project(&(), state.db.people_generation(), |response| {
                suggested_cards(&response.items)
            })
            .unwrap_or(0);
        return Ok(Json(serde_json::json!({ "items": [], "match_count": count })).into_response());
    }
    // The optional People header hint must never wait for a full review.
    if query.cached_only {
        return Ok(Json(
            memo.get(&(), state.db.people_generation())
                .unwrap_or_default(),
        )
        .into_response());
    }
    let _building = memo.building.lock().await;
    let generation = state.db.people_generation();
    if let Some(hit) = memo.get(&(), generation) {
        return Ok(Json(hit).into_response());
    }
    let epoch = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let graph = PeopleGraph::load(&state).await?;
    let faces = Arc::clone(state.ai.faces_index());
    let disconnected = tokio_util::sync::CancellationToken::new();
    let _request = disconnected.clone().drop_guard();
    let monitor = state.clone();
    let items = tokio::task::spawn_blocking(move || {
        let stop = || {
            disconnected.is_cancelled()
                || monitor.shutdown_token.is_cancelled()
                || epoch
                    != monitor
                        .resources
                        .release_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
        };
        review_candidates_until(&graph, &faces, &stop)
    })
    .await
    .map_err(|e| AppError::internal(format!("Merge suggestion worker panicked: {e}")))?
    .ok_or_else(|| AppError::conflict("People review was interrupted. Try again when ready."))?;

    let response = PersonMergeSuggestionsResponse { items };
    if !state.resources.constrained()
        && generation == state.db.people_generation()
        && epoch
            == state
                .resources
                .release_epoch
                .load(std::sync::atomic::Ordering::Acquire)
    {
        memo.put((), generation, &response);
    }
    Ok(Json(response).into_response())
}

/// Merges people who are clearly the same person (see [`plan_auto_merges_until`]). Returns how many
/// people were merged away.
pub(crate) async fn auto_merge_people(state: &Arc<AppState>) -> Result<u64, AppError> {
    let mut total = 0u64;
    for _ in 0..AUTO_MERGE_MAX_ROUNDS {
        let merged = auto_merge_round(state).await?;
        total += merged;
        if merged == 0 {
            break;
        }
    }
    if total > 0 {
        tracing::info!(
            merged = total,
            "merged people who are clearly the same person"
        );
    }
    Ok(total)
}

type MergePlan = Vec<(String, Vec<String>)>;
type EditRevision = (i64, i64);

async fn build_plan(
    state: &Arc<AppState>,
    background: bool,
) -> Result<(MergePlan, EditRevision), AppError> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let released = state
        .resources
        .release_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    // Face corrections can run concurrently with planning. Recheck this
    // revision inside the writer before applying the computed matches.
    let revision = state.db.read(repo::people_history::revision).await?;
    let load = PeopleGraph::load(state);
    let graph = if background {
        state
            .resources
            .background_read(epoch, load)
            .await
            .ok_or_else(|| AppError::conflict("Background face matching paused."))??
    } else {
        load.await?
    };
    let faces = Arc::clone(state.ai.faces_index());
    let sensitivity = state.resources.policy.read().sensitivity;
    let disconnected = tokio_util::sync::CancellationToken::new();
    let _request = disconnected.clone().drop_guard();
    let monitor = state.clone();
    let plan = tokio::task::spawn_blocking(move || {
        let stop = || {
            disconnected.is_cancelled()
                || monitor.shutdown_token.is_cancelled()
                || released
                    != monitor
                        .resources
                        .release_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                || (background && crate::ai::worker::analysis_interrupted(&monitor, epoch))
        };
        let mut agreement = Agreement::new(&graph, &faces);
        plan_auto_merges_until(
            &graph,
            sensitivity,
            &mut |from, to| agreement.towards(from, to, thresholds(sensitivity).2),
            &stop,
        )
    })
    .await
    .map_err(|e| AppError::internal(format!("People merge worker panicked: {e}")))?
    .ok_or_else(|| {
        AppError::conflict("People review was interrupted. Preview the changes again.")
    })?;

    let mut plan = plan;
    for (_, sources) in &mut plan {
        sources.sort();
    }
    plan.sort();
    Ok((plan, revision))
}

async fn auto_merge_round(state: &Arc<AppState>) -> Result<u64, AppError> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let suspended = || crate::ai::worker::analysis_interrupted(state, epoch);
    if !state.resources.policy.read().auto_merge {
        return Ok(0);
    }
    if suspended() {
        state.ai.auto_merge.lock().1 = true;
        return Ok(0);
    }
    let planned = build_plan(state, true).await;
    // Planning can take time. Recheck the user's current choice immediately
    // before writing anything and leave interrupted work pending.
    if !state.resources.policy.read().auto_merge {
        return Ok(0);
    }
    if suspended() {
        state.ai.auto_merge.lock().1 = true;
        return Ok(0);
    }
    let (plan, revision) = planned?;
    apply_plan(state, plan, false, Some(revision)).await
}

pub async fn preview_rebuild(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<MergePlan>, AppError> {
    Ok(Json(build_plan(&state, false).await?.0))
}
pub async fn apply_rebuild(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(request): ApiJson<ReviewedBatch>,
) -> Result<Json<u64>, AppError> {
    let (selected, versions) = request.into_parts();
    let _guard = state.ai.worker_lock.lock().await;
    let (mut plan, revision) = build_plan(&state, false).await?;
    let n = selected.len();
    let selected: HashSet<_> = selected.into_iter().collect();
    plan.retain(|p| selected.contains(p));
    if plan.len() != n {
        return Err(AppError::conflict(
            "People changed. Preview the repair again.",
        ));
    }
    // The same pair can still qualify after someone changes the name,
    // cover or membership. Check the profiles the reviewer actually saw,
    // in addition to rechecking eligibility and the plan's revision.
    Ok(Json(
        apply_checked_plan(&state, plan, true, Some(revision), versions)
            .await?
            .merged,
    ))
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum ReviewedBatch {
    Checked {
        groups: MergePlan,
        expected_versions: std::collections::BTreeMap<String, i64>,
    },
    // A previously opened web client still sends the list alone.
    Legacy(MergePlan),
}

impl ReviewedBatch {
    fn into_parts(self) -> (MergePlan, Option<std::collections::BTreeMap<String, i64>>) {
        match self {
            Self::Checked {
                groups,
                expected_versions,
            } => (groups, Some(expected_versions)),
            Self::Legacy(groups) => (groups, None),
        }
    }
}

#[derive(Default, serde::Serialize)]
struct MergeOutcome {
    merged: u64,
    people: Vec<PersonSummary>,
}

/// Save all reviewed cards in one undo entry. Unlike an automatic pass,
/// an explicit selection is all-or-nothing if another edit intervenes.
pub async fn merge_reviewed(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(request): ApiJson<ReviewedBatch>,
) -> Result<Json<serde_json::Value>, AppError> {
    let (groups, versions) = request.into_parts();
    if groups.len() > MAX_MERGE_SUGGESTIONS
        || groups.iter().map(|(_, ids)| ids.len()).sum::<usize>() > MAX_MERGE_SUGGESTIONS
    {
        return Err(AppError::validation("Too many suggestions in one batch."));
    }
    let plan = repo::people_history::reviewed_plan(&groups)?;
    let checked = versions.is_some();
    let outcome = apply_checked_plan(&state, plan, true, None, versions).await?;
    Ok(Json(if checked {
        serde_json::json!(outcome)
    } else {
        serde_json::json!(outcome.merged)
    }))
}

async fn apply_plan(
    state: &Arc<AppState>,
    plan: MergePlan,
    reviewed: bool,
    revision: Option<EditRevision>,
) -> Result<u64, AppError> {
    Ok(apply_checked_plan(state, plan, reviewed, revision, None)
        .await?
        .merged)
}

async fn apply_checked_plan(
    state: &Arc<AppState>,
    plan: MergePlan,
    reviewed: bool,
    revision: Option<EditRevision>,
    versions: Option<std::collections::BTreeMap<String, i64>>,
) -> Result<MergeOutcome, AppError> {
    if plan.is_empty() {
        return Ok(MergeOutcome::default());
    }
    let faces_idx = Arc::clone(state.ai.faces_index());
    let now_ms = Utc::now().timestamp_millis();
    let host = state.clone();
    let outcome = state
        .db
        .write(move |conn| {
            let enabled = host.resources.policy.read().auto_merge;
            if !reviewed
                && (!enabled
                    || host.resources.constrained()
                    || host.resources.busy()
                    || repo::ai::get_ai_index_state(conn)?.paused)
            {
                host.ai.auto_merge.lock().1 = enabled;
                return Ok(MergeOutcome::default());
            }
            if let Some(expected) = revision {
                if repo::people_history::revision(conn)? != expected {
                    if !reviewed {
                        host.ai.auto_merge.lock().1 = true;
                        return Ok(MergeOutcome::default());
                    }
                    return Err(truongphoto_db::DbError::InvalidArgument(
                        "People changed while comparing faces. Refresh and try again.".into(),
                    ));
                }
            }
            let people = plan
                .iter()
                .flat_map(|(target, sources)| {
                    std::iter::once(target.clone()).chain(sources.iter().cloned())
                })
                .collect::<Vec<_>>();
            if let Some(expected) = &versions {
                repo::people::check_versions(conn, &people, expected)?;
            }
            repo::people_history::record(
                conn,
                if reviewed { "Merge people" } else { "Automatic merges" },
                repo::people_history::Scope {
                    people,
                    faces: vec![],
                },
                |conn, _| {
                    let mut result = MergeOutcome::default();
                    // The plan was made from a snapshot a few seconds old: skip any group the user has
                    // changed since (renamed so two names now differ, said "not the same", or merged).
                    let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
                    for (target, sources) in &plan {
                        if !group_still_mergeable(conn, &dismissed, target, sources, !reviewed)? {
                            if reviewed {
                                return Err(truongphoto_db::DbError::InvalidArgument("Conflicting matches or changed people. Nothing was merged. Refresh or check the cards individually.".into()));
                            }
                            continue;
                        }
                        let saved = repo::people::merge_people(conn, sources, target, now_ms, true)?;
                        let remaining: bool = conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM people
                             WHERE id IN (SELECT value FROM json_each(?1)))",
                            [serde_json::to_string(sources)?],
                            |row| row.get(0),
                        )?;
                        if saved.is_none() || remaining {
                            return Err(truongphoto_db::DbError::InvalidArgument(
                                "A selected group could not be merged. Refresh People.".into(),
                            ));
                        }
                        crate::routes::people::recompute_person_centroid(
                            conn, &faces_idx, target, now_ms,
                        )?;
                        result.merged += sources.len() as u64;
                        if let (Some(_), Some((person, _))) = (&versions, saved) {
                            result.people.push(person);
                        }
                    }
                    Ok(result)
                },
            )
        })
        .await?;
    if outcome.merged > 0 {
        state.resources.insights.people_changed();
    }
    Ok(outcome)
}

/// Whether every member of a planned merge still exists, holds at most one name between them,
/// and has no "not the same" answer with another member.
fn group_still_mergeable(
    conn: &truongphoto_db::rusqlite::Connection,
    dismissed: &HashSet<(String, String)>,
    target: &str,
    sources: &[String],
    automatic: bool,
) -> Result<bool, truongphoto_db::DbError> {
    let members: Vec<&str> = std::iter::once(target)
        .chain(sources.iter().map(String::as_str))
        .collect();
    let mut names: HashSet<String> = HashSet::new();
    let mut has_curated = false;
    for id in &members {
        let Some(person) = repo::people::get_person_admin_unfiltered(conn, id)? else {
            return Ok(false);
        };
        if person.is_hidden || (automatic && has_curated && curated(&person)) {
            return Ok(false);
        }
        has_curated |= curated(&person);
        if automatic
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM faces WHERE person_id=?1 AND ignored=0
             GROUP BY asset_id HAVING COUNT(*)>1)",
                [*id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(false);
        }
        if let Some(name) = name_key(person.name.as_deref()) {
            names.insert(name);
        }
    }
    if names.len() > 1 {
        return Ok(false);
    }
    for (k, a) in members.iter().enumerate() {
        for b in &members[k + 1..] {
            if repo::insights::is_dismissed_pair(dismissed, a, b) || conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM faces a JOIN faces b ON a.asset_id=b.asset_id WHERE a.person_id=?1 AND b.person_id=?2)",
                [*a,*b], |r|r.get::<_,bool>(0))? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Complete linkage prevents two weakly related profiles joining via a third.
#[cfg(test)]
fn plan_auto_merges(
    graph: &PeopleGraph,
    sensitivity: Sensitivity,
    agreement: &mut dyn FnMut(usize, usize) -> f32,
) -> MergePlan {
    plan_auto_merges_until(graph, sensitivity, agreement, &|| false).unwrap()
}

fn plan_auto_merges_until(
    graph: &PeopleGraph,
    sensitivity: Sensitivity,
    agreement: &mut dyn FnMut(usize, usize) -> f32,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<MergePlan> {
    let compatible = |a: usize, b: usize, min_sim: f32| {
        graph.may_be_same(a, b)
            && !(curated(&graph.people[a]) && curated(&graph.people[b]))
            && !graph.seen_together(a, b)
            && graph.photos[a].repeated.is_empty()
            && graph.photos[b].repeated.is_empty()
            && graph.sim(a, b) >= min_sim
    };
    let (min_sim, min_agreement, _) = thresholds(sensitivity);
    let mut group_of: Vec<usize> = (0..graph.people.len()).collect();
    let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
    // A sample votes for just one destination and every automatic preset
    // requires a strict majority. Filter before sorting, so at most one
    // distinct eligible pair per source profile needs to be retained.
    let mut eligible = Vec::new();
    graph.visit_pairs(min_sim, cancelled, |batch| {
        for (i, j, sim) in batch {
            if cancelled() {
                return None;
            }
            if !compatible(i, j, min_sim) {
                continue;
            }
            let (from, to) = if graph.people[i].face_count <= graph.people[j].face_count {
                (i, j)
            } else {
                (j, i)
            };
            if agreement(from, to) >= min_agreement {
                eligible.push((i, j, sim));
            }
        }
        Some(())
    })?;
    rank_pairs(&mut eligible);
    for (i, j, _) in eligible {
        if cancelled() {
            return None;
        }
        let (gi, gj) = (group_of[i], group_of[j]);
        if gi == gj {
            continue;
        }
        let left = members.get(&gi).cloned().unwrap_or_else(|| vec![i]);
        let right = members.get(&gj).cloned().unwrap_or_else(|| vec![j]);
        let group_min = min_sim;
        if !left
            .iter()
            .all(|&a| right.iter().all(|&b| compatible(a, b, group_min)))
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

    Some(
        members
            .into_values()
            .filter(|g| g.len() > 1)
            .filter_map(|g| {
                let people: Vec<&PersonSummary> = g.iter().map(|&i| &graph.people[i]).collect();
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
            .collect(),
    )
}

/// `POST /api/people/merge-suggestions/auto` (RequireAdmin): merge the obvious matches now.
pub async fn merge_obvious_people(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _guard = state.ai.worker_lock.lock().await;
    let (plan, revision) = build_plan(&state, false).await?;
    let people_merged = apply_plan(&state, plan, true, Some(revision)).await?;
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
            if req.person_a == req.person_b {
                return Err(truongphoto_db::DbError::InvalidArgument(
                    "Choose two different profiles.".into(),
                ));
            }
            let ids = vec![req.person_a.clone(), req.person_b.clone()];
            if let Some(expected) = &req.expected_versions {
                repo::people::check_versions(conn, &ids, expected)?;
            }
            for id in &ids {
                if repo::people::get_person_admin_unfiltered(conn, id)?.is_none() {
                    return Err(truongphoto_db::DbError::InvalidArgument(
                        "Refresh People, a group has changed.".into(),
                    ));
                }
            }
            repo::people_history::record(
                conn,
                "Keep people apart",
                repo::people_history::Scope {
                    people: ids,
                    faces: vec![],
                },
                |db, _| {
                    repo::insights::dismiss_person_merge(db, &req.person_a, &req.person_b, now_ms)
                },
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Unnamed groups at least this similar to a named person are offered as "is this also …?".
const LOOKALIKE_MIN_SIMILARITY: f32 = 0.42;

const MAX_LOOKALIKES: usize = 24;

mod lookalikes;
pub(crate) use lookalikes::person_lookalikes;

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

    #[test]
    fn cached_match_count_excludes_repeated_and_transitive_cards() {
        let pair = |a, b| PersonMergeSuggestion {
            keep: person(a, None, 3),
            merge: person(b, None, 2),
            similarity: 0.8,
            confidence: 1.0,
        };
        let choices = [
            pair("a", "b"),
            pair("a", "d"),
            pair("b", "c"),
            pair("q", "a"),
            pair("e", "d"),
            pair("x", "c"),
        ];
        assert_eq!(suggested_cards(&choices), 2);
        assert_eq!(suggested_cards(&choices[2..3]), 1);
    }

    /// Unit vector at `deg` degrees in the plane (cosine of two = cos of the angle between).
    fn at(deg: f32) -> Vec<f32> {
        let r = deg.to_radians();
        vec![r.cos(), r.sin()]
    }

    fn graph(people: Vec<(PersonSummary, Vec<f32>)>) -> PeopleGraph {
        let (people, centroids): (Vec<_>, Vec<_>) = people.into_iter().unzip();
        PeopleGraph {
            neighbors: Default::default(),
            samples: vec![Vec::new(); people.len()],
            photos: vec![Default::default(); people.len()],
            people,
            centroids,
            dismissed: HashSet::new(),
        }
    }

    fn ids(plan: &[(String, Vec<String>)]) -> Vec<Vec<String>> {
        let mut groups: Vec<Vec<String>> = plan
            .iter()
            .map(|(t, s)| {
                let mut g: Vec<String> = s.clone();
                g.push(t.clone());
                g.sort();
                g
            })
            .collect();
        groups.sort();
        groups
    }

    #[test]
    fn dense_reviews_keep_late_strong_pairs_and_cancellation_returns_no_plan() {
        let mut rows: Vec<_> = (0..PAIR_ROWS * 2)
            .map(|i| (person(&format!("p{i}"), None, 5), at((i as f32) * 0.2)))
            .collect();
        // This exact match arrives after a page with thousands of candidates.
        rows.push((person("late-a", None, 7), at(180.)));
        rows.push((person("late-b", None, 7), at(180.)));
        let g = graph(rows);
        let tmp = tempfile::tempdir().unwrap();
        let idx = HybridVectorIndex::open_deferred(tmp.path(), "test", 2).unwrap();
        let cards = review_candidates(&g, &idx);
        assert_eq!(cards.len(), MAX_MERGE_SUGGESTIONS);
        assert!(cards[0].keep.id.starts_with("late-") && cards[0].merge.id.starts_with("late-"));
        assert!(cards.windows(2).all(|w| w[0].similarity >= w[1].similarity));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stop = || calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > PAIR_ROWS;
        assert!(review_candidates_until(&g, &idx, &stop).is_none());
        assert!(plan_auto_merges_until(&g, Sensitivity::Balanced, &mut |_, _| 1., &stop).is_none());
    }

    #[test]
    fn even_identical_centroids_need_independent_votes() {
        let g = graph(vec![
            (person("a", None, 2), at(0.)),
            (person("b", None, 5), at(0.)),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let idx = HybridVectorIndex::open(tmp.path(), "test", 2).unwrap();
        let mut votes = Agreement::new(&g, &idx);
        votes.cache.insert(0, (HashMap::from([(1, 2)]), 2));
        for preset in [
            Sensitivity::Conservative,
            Sensitivity::Balanced,
            Sensitivity::Aggressive,
        ] {
            assert!(plan_auto_merges(&g, preset, &mut |from, to| votes.towards(
                from,
                to,
                thresholds(preset).2
            ))
            .is_empty());
        }
        assert_eq!(votes.between(0, 1), 1.);
    }

    /// Uses no model, external library or identifying data. Each planted
    /// pair has four distinct sample vectors per profile. Exercise the
    /// same review and voting code as the UI.
    #[test]
    #[ignore = "large synthetic People benchmark (use --release -- --ignored --nocapture)"]
    fn synthetic_people_scale() {
        use std::time::Instant;
        const PROFILES: usize = 24_000;
        let mut seed = 928_371u64;
        let mut face = || {
            let v: Vec<_> = (0..512)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed >> 40) as f32 / 8_388_608. - 1.
                })
                .collect();
            l2_normalize(&v)
        };
        let mix = |v: &[f32], noise: &[f32], ratio: f32| {
            let varied: Vec<_> = v.iter().zip(noise).map(|(x, y)| x + ratio * y).collect();
            l2_normalize(&varied)
        };
        let pair = |a: &str, b: &str| (a.min(b).to_owned(), a.max(b).to_owned());
        let tmp = tempfile::tempdir().unwrap();
        let index = HybridVectorIndex::open_deferred(tmp.path(), "faces", 512).unwrap();
        let mut g = graph(
            (0..PROFILES)
                .map(|i| (person(&format!("p{i:05}"), None, 4), face()))
                .collect(),
        );
        let mut expected = HashSet::new();
        for i in 0..160 {
            let j = PROFILES - 1 - i;
            g.centroids[j] = mix(&g.centroids[i], &face(), 0.75);
            for who in [i, j] {
                for _ in 0..4 {
                    let slot = index.flat_count() as u32;
                    index
                        .add(slot, &mix(&g.centroids[who], &face(), 0.32))
                        .unwrap();
                    g.samples[who].push(slot);
                }
            }
            let ids = pair(&g.people[i].id, &g.people[j].id);
            match i {
                0..100 => {
                    expected.insert(ids);
                }
                100..120 => {
                    g.photos[i].assets.insert(i as u32);
                    g.photos[j].assets.insert(i as u32);
                }
                120..140 => {
                    g.dismissed.insert(ids);
                }
                _ => {
                    g.people[i].name = Some("Person A".into());
                    g.people[j].name = Some("Person B".into());
                }
            }
        }
        let start = Instant::now();
        let cards = review_candidates(&g, &index);
        let review_time = start.elapsed();
        assert_eq!(cards.len(), expected.len());
        assert_eq!(
            cards
                .iter()
                .map(|p| pair(&p.keep.id, &p.merge.id))
                .collect::<HashSet<_>>(),
            expected
        );
        let start = Instant::now();
        let mut votes = Agreement::new(&g, &index);
        let plan = plan_auto_merges(&g, Sensitivity::Balanced, &mut |a, b| {
            votes.towards(a, b, 3)
        });
        let plan_time = start.elapsed();
        assert_eq!(plan.len(), expected.len());
        assert_eq!(
            plan.iter()
                .map(|(id, others)| {
                    assert_eq!(others.len(), 1);
                    pair(id, &others[0])
                })
                .collect::<HashSet<_>>(),
            expected
        );
        assert!(!index.graph_loaded());
        println!("[people] {PROFILES} profiles, 100 correct pairs and 60 exclusions, review {review_time:.2?}, plan {plan_time:.2?}");

        drop(votes);
        drop(g);
        let mut nodes = Vec::new();
        let mut photos = Vec::new();
        for p in 0..2000u32 {
            let base = face();
            for shot in 0..6 {
                nodes.push((p * 6 + shot, mix(&base, &face(), 0.55)));
                photos.push(format!("picture-{shot}"));
            }
        }
        let start = Instant::now();
        let groups = truongphoto_ai::clustering::cluster_faces_in_place_until(
            &mut nodes,
            Some(&photos),
            0.55,
            3,
            42,
            &|| false,
        )
        .unwrap();
        assert_eq!(groups.len(), 2000);
        assert!(groups
            .iter()
            .all(|g| g.len() == 6 && g.iter().all(|id| id / 6 == g[0] / 6)));
        println!(
            "[people] 12,000 faces, 2,000 complete groups, no mixed groups in {:.2?}",
            start.elapsed()
        );
    }

    /// Exercise the actual review and automatic rules without running a
    /// model or changing an original library. Report aggregate counts only.
    #[test]
    #[ignore = "requires TP_READONLY_LIBRARY with its matching faces file"]
    fn measure_people_review_on_readonly_copy() -> anyhow::Result<()> {
        use std::time::{Duration, Instant};
        use truongphoto_db::rusqlite::{backup::Backup, Connection, OpenFlags};
        let path = std::path::PathBuf::from(
            std::env::var_os("TP_READONLY_LIBRARY").expect("database path"),
        );
        let source = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        source.pragma_update(None, "query_only", "ON")?;
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "temp_store", "MEMORY")?;
        Backup::new(&source, &mut db)?.run_to_completion(1024, Duration::from_millis(1), None)?;
        drop(source);
        db.pragma_update(None, "foreign_keys", "ON")?;
        truongphoto_db::migrations::run_migrations(&mut db)?;
        db.pragma_update(None, "query_only", "ON")?;
        let folder = tempfile::tempdir()?;
        for file in ["faces.f16", "faces.tombstones.roar"] {
            let src = path.with_file_name("vectors").join(file);
            if src.is_file() {
                std::fs::copy(src, folder.path().join(file))?;
            }
        }
        assert!(folder.path().join("faces.f16").is_file());
        let faces = HybridVectorIndex::open(folder.path(), "faces", 512)?;
        let start = Instant::now();
        let graph = PeopleGraph::from_db(&db)?;
        let load = start.elapsed();
        let review = review_candidates(&graph, &faces);
        println!("{} profiles, {} possible pairs for review, {} high-confidence preselected. Load {:?}, total {:?}",
            graph.people.len(),review.len(),review.iter().filter(|p|p.confidence>=0.85&&p.similarity>=0.7).count(),load,start.elapsed());
        let mut votes = Agreement::new(&graph, &faces);
        for sensitivity in [
            Sensitivity::Conservative,
            Sensitivity::Balanced,
            Sensitivity::Aggressive,
        ] {
            let plan = plan_auto_merges(&graph, sensitivity, &mut |a, b| {
                votes.towards(a, b, thresholds(sensitivity).2)
            });
            println!(
                "{sensitivity:?} would merge {} profiles into {} groups",
                plan.iter().map(|(_, ids)| ids.len()).sum::<usize>(),
                plan.len()
            );
            for (target, sources) in &plan {
                assert!(group_still_mergeable(
                    &db,
                    &graph.dismissed,
                    target,
                    sources,
                    true
                )?);
            }
        }
        // Compare the large-library path against the exhaustive default.
        if graph.people.len() <= EXACT_REVIEW_LIMIT {
            let mut indexed = graph;
            let now = Instant::now();
            indexed.neighbors =
                std::sync::OnceLock::from(Some(truongphoto_ai::clustering::FaceNeighbors::new(
                    indexed.centroids.iter().map(Vec::as_slice),
                )));
            let approximate = review_candidates(&indexed, &faces);
            let ids = |items: &[PersonMergeSuggestion]| {
                items
                    .iter()
                    .map(|p| (p.keep.id.clone(), p.merge.id.clone()))
                    .collect::<HashSet<_>>()
            };
            let found = ids(&approximate);
            let wanted = ids(&review);
            println!("Indexed review took {:?}, {} of {} pairs recovered, {} extra, {} weaker matches supported by sample votes",
                now.elapsed(), found.intersection(&wanted).count(), wanted.len(),
                found.difference(&wanted).count(),
                review.iter().filter(|p| p.similarity < SUGGESTION_ALWAYS_SIMILARITY).count());
        }
        Ok(())
    }

    #[test]
    fn potential_mixed_identities_are_never_merged_automatically() {
        let mut g = graph(vec![
            (person("a", None, 10), at(0.0)),
            (person("b", None, 9), at(1.0)),
        ]);
        assert_eq!(
            plan_auto_merges(&g, Sensitivity::Conservative, &mut |_, _| 1.0).len(),
            1
        );
        for index in [0, 1] {
            g.photos.fill(Default::default());
            g.photos[index].repeated.insert(1);
            assert!(plan_auto_merges(&g, Sensitivity::Aggressive, &mut |_, _| 1.0).is_empty());
        }
    }

    #[test]
    fn matching_names_and_pins_still_need_an_explicit_decision() {
        let mut g = graph(vec![
            (person("a", Some("Ánh"), 10), at(0.0)),
            (person("b", Some("ánh"), 7), at(0.0)),
            (person("c", None, 5), at(0.0)),
        ]);
        assert!(g.may_be_same(0, 1));
        let plan = plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 1.0);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].1, vec!["c".to_string()]);
        g.people[1].name = None;
        g.people[1].is_pinned = true;
        g.people[2].is_pinned = true;
        assert!(plan_auto_merges(&g, Sensitivity::Aggressive, &mut |_, _| 1.0).is_empty());
    }

    #[test]
    fn chains_and_dismissed_pairs_never_merge() {
        // A-C and C-B are ~0.8 alike (37 degrees apart) but A-B only ~0.3 (74 degrees).
        let g = graph(vec![
            (person("a", None, 10), at(0.0)),
            (person("b", None, 9), at(74.0)),
            (person("c", None, 3), at(37.0)),
        ]);
        let groups = ids(&plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| {
            1.0
        }));
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert!(
            groups[0] == ["a", "c"] || groups[0] == ["b", "c"],
            "{groups:?}"
        );

        // Two near-identical groups the user said are different stay apart.
        let mut g = graph(vec![
            (person("d", None, 5), at(0.0)),
            (person("e", None, 5), at(5.0)),
        ]);
        assert_eq!(
            plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 1.0).len(),
            1
        );
        g.dismissed.insert(("d".to_string(), "e".to_string()));
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 1.0).is_empty());

        // Differently named people never merge, even when identical.
        let g = graph(vec![
            (person("f", Some("Ann"), 5), at(0.0)),
            (person("g", Some("Bea"), 5), at(0.0)),
        ]);
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 1.0).is_empty());
    }

    #[test]
    fn merges_less_alike_groups_only_when_their_faces_agree_and_never_seen_together() {
        // ~0.64 alike (50 degrees): only merged when the smaller group's faces point the same way.
        let g = graph(vec![
            (person("a", None, 40), at(0.0)),
            (person("b", None, 4), at(50.0)),
        ]);
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 0.3).is_empty());
        assert_eq!(
            ids(&plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| {
                0.8
            })),
            [["a", "b"]]
        );

        // Weak links are now reserved for review, including tiny groups.
        assert!(plan_auto_merges(&g, Sensitivity::Conservative, &mut |_, _| 1.).is_empty());
        assert_eq!(
            plan_auto_merges(&g, Sensitivity::Aggressive, &mut |_, _| 0.7).len(),
            1
        );
        let g = graph(vec![
            (person("e", None, 40), at(0.0)),
            (person("f", None, 3), at(58.0)),
        ]);
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 0.7).is_empty());
        let g = graph(vec![
            (person("e", None, 40), at(0.0)),
            (person("f", None, 30), at(58.0)),
        ]);
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 0.7).is_empty());

        // Seen together in a photo: two people, however alike.
        let mut g = graph(vec![
            (person("c", None, 40), at(0.0)),
            (person("d", None, 30), at(3.0)),
        ]);
        g.photos[0].assets.insert(1);
        g.photos[1].assets.insert(1);
        assert!(plan_auto_merges(&g, Sensitivity::Balanced, &mut |_, _| 1.0).is_empty());
    }
}
