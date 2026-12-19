//! People: merge suggestions, automatic merging of people who are clearly the same person, and
//! "Is this also …?".

use super::{keep_first, memo_get, memo_put, MemoMap};
use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use truongphoto_ai::{
    decode_centroid_le, l2_normalize, vote_face_neighbours, FaceNeighbour, HybridVectorIndex,
    NEIGHBOUR_VOTE_K,
};
use truongphoto_core::{
    DismissPersonMergeRequest, PersonMergeSuggestion, PersonMergeSuggestionsResponse,
    PersonSummary, RbacScope,
};
use truongphoto_db::repo;

/// People whose average faces are at least this similar may be suggested as the same person.
const MERGE_SUGGESTION_MIN_SIMILARITY: f32 = 0.5;
/// Below this share of the smaller group's faces pointing at the other person, a pair is only
/// suggested when the average faces are very alike (most of its faces belong to someone else,
/// so asking would mostly be noise).
const SUGGESTION_MIN_CONFIDENCE: f32 = 0.5;
const SUGGESTION_ALWAYS_SIMILARITY: f32 = 0.65;
/// Two unnamed groups are only worth asking about when one has at least this many faces.
const SUGGESTION_MIN_FACES: u64 = 5;
const MAX_MERGE_SUGGESTIONS: usize = 400;

/// People whose average faces are at least this similar are merged automatically. Different
/// people essentially never score this high, while one person split into groups often does.
pub(crate) const AUTO_MERGE_MIN_SIMILARITY: f32 = 0.75;
/// Less alike pairs are also merged automatically when most of the smaller group's faces are
/// closest to the other person (measured on a real library: about 95% right, versus about 50%
/// for similarity alone at this level).
const AUTO_MERGE_AGREEMENT_SIMILARITY: f32 = 0.6;
const AUTO_MERGE_MIN_AGREEMENT: f32 = 0.6;
/// Small groups (a few photos of someone) merge into the person most of their faces are closest
/// to at a lower similarity: a wrong merge moves only a few faces, and asking about each of them
/// is what makes reviewing tiring.
const AUTO_MERGE_SMALL_GROUP_FACES: u64 = 10;
const AUTO_MERGE_SMALL_MIN_AGREEMENT: f32 = 0.5;
/// Every pair inside an automatically merged group must be at least this alike (a small group
/// joining is judged by the person its faces point to, so it only has to be compatible with the
/// group's other members: never in the same photo, no "not the same" answer, no second name).
const AUTO_MERGE_GROUP_MIN_SIMILARITY: f32 = 0.55;
/// Merging changes average faces, which can make further matches clear: repeat up to this often.
const AUTO_MERGE_MAX_ROUNDS: usize = 4;

/// Faces sampled per person to see which other person each face is closest to.
const AGREEMENT_SAMPLE_FACES: usize = 24;
/// A face only counts towards another person's average face when at least this similar to it
/// (face to face, the nearest-faces vote uses its own stricter bar).
const AGREEMENT_MIN_FACE_SIMILARITY: f32 = 0.45;
/// People this far from a group's average face can't be any of its faces' closest match.
const AGREEMENT_COMPETITOR_SIMILARITY: f32 = 0.35;

static SUGGESTIONS_MEMO: std::sync::LazyLock<MemoMap<PersonMergeSuggestionsResponse>> =
    std::sync::LazyLock::new(Default::default);

/// How long the people graph is reused while photos are being analysed. New faces arrive every
/// few seconds then, and rebuilding the graph reads every face in the library (seconds of work
/// and a burst of memory on a large library), so suggestions may lag new faces by this much.
/// Any other change (a merge, a rename, a dismissed pair, photos added or trashed) rebuilds it.
const GRAPH_REUSE_WHILE_ANALYSING: std::time::Duration = std::time::Duration::from_secs(60);

/// The last people graph built, with the library state it was read at.
struct CachedGraph {
    serial: u64,
    write_generation: u64,
    ai_generation: u64,
    people_generation: u64,
    built: std::time::Instant,
    graph: Arc<PeopleGraph>,
}

static GRAPH_CACHE: parking_lot::Mutex<Option<CachedGraph>> = parking_lot::Mutex::new(None);
/// One build at a time: opening People and a person together shares a single build.
static GRAPH_BUILD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Everything the people matchers need, read once: unhidden people with an average face, a
/// sample of each person's faces, who appears together in photos, and "not the same" answers.
struct PeopleGraph {
    people: Vec<PersonSummary>,
    /// Unit-length average faces, aligned with `people`.
    centroids: Vec<Vec<f32>>,
    /// Sampled face vector ids per person, aligned with `people`.
    samples: Vec<Vec<u32>>,
    /// Photos shared by two people, keyed `(lower index, higher index)`.
    shared: HashMap<(usize, usize), u32>,
    dismissed: HashSet<(String, String)>,
    /// All face vector ids per person, aligned with `people`.
    faces_of: Vec<RoaringBitmap>,
    /// Person index and quality of each face vector id.
    owner_of: HashMap<u32, (usize, Option<f32>)>,
    /// Faces not assigned to anyone (they compete in the nearest-faces vote as unknown).
    unassigned: RoaringBitmap,
}

impl PeopleGraph {
    /// The current graph, shared: reused while the people and photos it was read from are
    /// unchanged (see [`GRAPH_REUSE_WHILE_ANALYSING`]). Returns it with a serial number that
    /// changes whenever it was rebuilt.
    async fn shared(state: &AppState) -> Result<(Arc<Self>, u64), AppError> {
        let fresh = |cache: &Option<CachedGraph>, write: u64, ai: u64, people: u64| {
            cache.as_ref().and_then(|c| {
                (c.write_generation == write
                    && c.people_generation == people
                    && (c.ai_generation == ai || c.built.elapsed() < GRAPH_REUSE_WHILE_ANALYSING))
                    .then(|| (Arc::clone(&c.graph), c.serial))
            })
        };
        let generations = || {
            let write = state.db.write_generation();
            let ai = state.db.any_generation().wrapping_sub(write);
            (write, ai, state.ai.people_generation())
        };
        let (write, ai, people) = generations();
        if let Some(hit) = fresh(&GRAPH_CACHE.lock(), write, ai, people) {
            return Ok(hit);
        }
        let _build = GRAPH_BUILD.lock().await;
        // Read before the build, so a change made while it runs makes the next call rebuild.
        let (write, ai, people) = generations();
        if let Some(hit) = fresh(&GRAPH_CACHE.lock(), write, ai, people) {
            return Ok(hit);
        }
        let graph = Arc::new(Self::load(state).await?);
        let mut cache = GRAPH_CACHE.lock();
        let serial = cache.as_ref().map_or(1, |c| c.serial.wrapping_add(1));
        *cache = Some(CachedGraph {
            serial,
            write_generation: write,
            ai_generation: ai,
            people_generation: people,
            built: std::time::Instant::now(),
            graph: Arc::clone(&graph),
        });
        Ok((graph, serial))
    }

    async fn load(state: &AppState) -> Result<Self, AppError> {
        let (people, centroids, dismissed, samples, shared, owners, unassigned) = state
            .db
            .read(|conn| {
                Ok((
                    repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?,
                    repo::ai::list_person_centroids(conn)?,
                    repo::insights::list_person_merge_dismissals(conn)?,
                    repo::people::sample_face_vector_ids_by_person(conn, AGREEMENT_SAMPLE_FACES)?,
                    repo::people::count_shared_photos_between_people(conn)?,
                    repo::ai::list_assigned_face_owners(conn)?,
                    repo::ai::list_unassigned_faces_with_quality(conn)?,
                ))
            })
            .await?;
        let mut by_id: HashMap<String, PersonSummary> =
            people.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut graph = PeopleGraph {
            people: Vec::new(),
            centroids: Vec::new(),
            samples: Vec::new(),
            shared: HashMap::new(),
            dismissed,
            faces_of: Vec::new(),
            owner_of: HashMap::new(),
            unassigned: unassigned.iter().map(|&(_, vid, _, _)| vid).collect(),
        };
        let mut samples = samples;
        for (pid, _, blob) in centroids {
            let Some(vec) = decode_centroid_le(&blob).filter(|v| !v.is_empty()) else {
                continue;
            };
            let Some(person) = by_id.remove(&pid) else {
                continue;
            };
            graph.samples.push(samples.remove(&pid).unwrap_or_default());
            graph.centroids.push(l2_normalize(&vec));
            graph.people.push(person);
        }
        let index: HashMap<&str, usize> = graph
            .people
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id.as_str(), i))
            .collect();
        for ((a, b), n) in shared {
            if let (Some(&i), Some(&j)) = (index.get(a.as_str()), index.get(b.as_str())) {
                graph.shared.insert((i.min(j), i.max(j)), n);
            }
        }
        let mut faces_of = vec![RoaringBitmap::new(); graph.people.len()];
        let mut owner_of = HashMap::with_capacity(owners.len());
        for (vid, person_id, _, quality) in owners {
            if let Some(&i) = index.get(person_id.as_str()) {
                faces_of[i].insert(vid);
                owner_of.insert(vid, (i, quality));
            }
        }
        graph.faces_of = faces_of;
        graph.owner_of = owner_of;
        Ok(graph)
    }

    fn sim(&self, a: usize, b: usize) -> f32 {
        dot(&self.centroids[a], &self.centroids[b])
    }

    fn shared_photos(&self, a: usize, b: usize) -> u32 {
        self.shared.get(&(a.min(b), a.max(b))).copied().unwrap_or(0)
    }

    /// Seen together in at most a stray photo or two (a wrongly matched face, a photo of a
    /// photo): one shared photo, or 2% of the smaller person's faces when that is more. Only for
    /// pairs shown to the user; automatic merges need no shared photo at all.
    fn shared_ok(&self, a: usize, b: usize) -> bool {
        let smaller = self.people[a].face_count.min(self.people[b].face_count);
        let allowed = u32::try_from(smaller / 50).unwrap_or(u32::MAX).max(1);
        self.shared_photos(a, b) <= allowed
    }

    /// Two people the user named differently, or said are different, are never the same.
    fn may_be_same(&self, a: usize, b: usize) -> bool {
        let (pa, pb) = (&self.people[a], &self.people[b]);
        let names_differ = matches!(
            (name_key(pa.name.as_deref()), name_key(pb.name.as_deref())),
            (Some(x), Some(y)) if x != y
        );
        !names_differ && !repo::insights::is_dismissed_pair(&self.dismissed, &pa.id, &pb.id)
    }

    /// Pairs at least `min` alike, strongest first.
    fn similar_pairs(&self, min: f32) -> Vec<(usize, usize, f32)> {
        use rayon::prelude::*;
        let mut pairs: Vec<(usize, usize, f32)> = (0..self.people.len())
            .into_par_iter()
            .flat_map_iter(|i| {
                (i + 1..self.people.len()).filter_map(move |j| {
                    let s = self.sim(i, j);
                    (s >= min).then_some((i, j, s))
                })
            })
            .collect();
        pairs.sort_by(|x, y| y.2.total_cmp(&x.2));
        pairs
    }

    /// For each sampled face of person `a`, the other person it is closest to (when at least
    /// [`AGREEMENT_MIN_FACE_SIMILARITY`] alike), and also the person most of its nearest faces
    /// belong to (so a group that is another look of someone, like profiles, agrees with them
    /// even when their average face differs; same vote as for new faces, with unassigned faces
    /// competing as unknown). Returns `(person -> faces, faces read)`.
    fn closest_people(&self, a: usize, faces: &HybridVectorIndex) -> (HashMap<usize, u32>, u32) {
        let competitors: Vec<usize> = (0..self.people.len())
            .filter(|&j| j != a && self.sim(a, j) >= AGREEMENT_COMPETITOR_SIMILARITY)
            .collect();
        let mut competitor_faces = RoaringBitmap::new();
        for &j in &competitors {
            competitor_faces |= &self.faces_of[j];
        }
        let voters = &competitor_faces | &self.unassigned;
        let mut counts: HashMap<usize, u32> = HashMap::new();
        let mut read = 0u32;
        for &vid in &self.samples[a] {
            let Some(face) = faces.flat().get_f32(vid) else {
                continue;
            };
            let face = l2_normalize(&face);
            read += 1;
            let best = competitors
                .iter()
                .map(|&j| (j, dot(&face, &self.centroids[j])))
                .max_by(|x, y| x.1.total_cmp(&y.1))
                .filter(|&(_, s)| s >= AGREEMENT_MIN_FACE_SIMILARITY)
                .map(|(j, _)| j);
            if let Some(j) = best {
                *counts.entry(j).or_insert(0) += 1;
            }
            if competitor_faces.is_empty() {
                continue;
            }
            let hits = faces
                .search_hybrid(&face, &voters, NEIGHBOUR_VOTE_K)
                .map(|(hits, _)| hits)
                .unwrap_or_default();
            let neighbours: Vec<FaceNeighbour<'_>> = hits
                .iter()
                .map(|&(v, similarity)| match self.owner_of.get(&v) {
                    Some(&(j, quality)) => FaceNeighbour::new(
                        Some(self.people[j].id.as_str()),
                        quality,
                        similarity,
                        false,
                    ),
                    None => FaceNeighbour::new(None, None, similarity, false),
                })
                .collect();
            let competitor_of = |pid: &str| {
                competitors
                    .iter()
                    .copied()
                    .find(|&j| self.people[j].id == pid)
            };
            let voted = vote_face_neighbours(&neighbours, |pid| {
                competitor_of(pid).map(|j| dot(&face, &self.centroids[j]))
            })
            .and_then(competitor_of);
            if let Some(j) = voted.filter(|&j| Some(j) != best) {
                *counts.entry(j).or_insert(0) += 1;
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
        self.towards(from, to)
    }

    fn towards(&mut self, from: usize, to: usize) -> f32 {
        let (graph, faces) = (self.graph, self.faces);
        let (counts, read) = self
            .cache
            .entry(from)
            .or_insert_with(|| graph.closest_people(from, faces));
        if *read == 0 {
            0.0
        } else {
            counts.get(&to).copied().unwrap_or(0) as f32 / *read as f32
        }
    }
}

/// A person's name as compared for "same person": trimmed, ignoring case; `None` when unnamed.
fn name_key(name: Option<&str>) -> Option<String> {
    let name = name?.trim();
    (!name.is_empty()).then(|| name.to_lowercase())
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// `GET /api/people/merge-suggestions` (RequireAdmin): people who may be the same person.
pub async fn list_merge_suggestions(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<PersonMergeSuggestionsResponse>, AppError> {
    let (graph, generation) = PeopleGraph::shared(&state).await?;
    if let Some(hit) = memo_get(&SUGGESTIONS_MEMO, "admin", generation) {
        return Ok(Json(hit));
    }
    let faces = Arc::clone(state.ai.faces_index());
    // On the small background pool: comparing every pair of people is seconds of work on a big
    // library and shouldn't take over every core while the app is in use.
    let items = tokio::task::spawn_blocking(move || {
        truongphoto_ai::run_on_background_pool(|| merge_suggestions(&graph, &faces))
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

/// People who may be the same person, most alike first.
fn merge_suggestions(graph: &PeopleGraph, faces: &HybridVectorIndex) -> Vec<PersonMergeSuggestion> {
    {
        let mut agreement = Agreement::new(graph, faces);
        let mut out = Vec::new();
        for (i, j, similarity) in graph.similar_pairs(MERGE_SUGGESTION_MIN_SIMILARITY) {
            let (a, b) = (&graph.people[i], &graph.people[j]);
            let shared = graph.shared_photos(i, j);
            // Seen together in more than a stray photo or two: certainly two people.
            if !graph.shared_ok(i, j) || !graph.may_be_same(i, j) {
                continue;
            }
            let named = a.name.is_some() || b.name.is_some();
            if !named && a.face_count.max(b.face_count) < SUGGESTION_MIN_FACES {
                continue;
            }
            let confidence = agreement.between(i, j);
            if confidence < SUGGESTION_MIN_CONFIDENCE && similarity < SUGGESTION_ALWAYS_SIMILARITY {
                continue;
            }
            let (keep, merge) = if keep_first(a, b) { (a, b) } else { (b, a) };
            out.push(PersonMergeSuggestion {
                keep: keep.clone(),
                merge: merge.clone(),
                similarity,
                // One shared photo may be a stray face, but never pre-select such a pair.
                confidence: if shared > 0 { 0.0 } else { confidence },
            });
            if out.len() >= MAX_MERGE_SUGGESTIONS {
                break;
            }
        }
        out
    }
}

/// Merges people who are clearly the same person (see [`plan_auto_merges`]). Returns how many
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
        state.ai.people_changed();
    }
    Ok(total)
}

/// One pass of [`plan_auto_merges`] over the current people. Returns how many were merged away.
async fn auto_merge_round(state: &Arc<AppState>) -> Result<u64, AppError> {
    let graph = PeopleGraph::load(state).await?;
    let faces = Arc::clone(state.ai.faces_index());
    let plan: Vec<(String, Vec<String>)> = tokio::task::spawn_blocking(move || {
        let mut agreement = Agreement::new(&graph, &faces);
        plan_auto_merges(&graph, &mut |from, to| agreement.towards(from, to))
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
            // The plan was made from a snapshot a few seconds old: skip any group the user has
            // changed since (renamed so two names now differ, said "not the same", or merged).
            let dismissed = repo::insights::list_person_merge_dismissals(conn)?;
            for (target, sources) in &plan {
                if !group_still_mergeable(conn, &dismissed, target, sources)? {
                    continue;
                }
                if repo::people::merge_people(conn, sources, target, now_ms, true)?.is_some() {
                    crate::routes::people::recompute_person_centroid(
                        conn, &faces_idx, target, now_ms,
                    )?;
                    merged += sources.len() as u64;
                }
            }
            Ok(merged)
        })
        .await?;
    Ok(merged)
}

/// Whether every member of a planned merge still exists, holds at most one name between them,
/// and has no "not the same" answer with another member.
fn group_still_mergeable(
    conn: &truongphoto_db::rusqlite::Connection,
    dismissed: &HashSet<(String, String)>,
    target: &str,
    sources: &[String],
) -> Result<bool, truongphoto_db::DbError> {
    let members: Vec<&str> = std::iter::once(target)
        .chain(sources.iter().map(String::as_str))
        .collect();
    let mut names: HashSet<String> = HashSet::new();
    for id in &members {
        let Some(person) = repo::people::get_person_admin_unfiltered(conn, id)? else {
            return Ok(false);
        };
        if person.is_hidden {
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
            if repo::insights::is_dismissed_pair(dismissed, a, b) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Plans automatic merges with complete linkage. Groups grow along clear matches: average faces
/// at least [`AUTO_MERGE_MIN_SIMILARITY`] alike; or at least [`AUTO_MERGE_AGREEMENT_SIMILARITY`]
/// with [`AUTO_MERGE_MIN_AGREEMENT`] of the smaller group's faces closest to the other; or a
/// group of at most [`AUTO_MERGE_SMALL_GROUP_FACES`] faces, at least
/// [`MERGE_SUGGESTION_MIN_SIMILARITY`] alike, with [`AUTO_MERGE_SMALL_MIN_AGREEMENT`] of its faces
/// closest to the other. Groups only join while *every* pair is alike enough, never appears
/// together in a photo, wasn't answered "not the same", and holds at most one name.
/// Returns `(target, sources)` per group.
fn plan_auto_merges(
    graph: &PeopleGraph,
    // Share of `from`'s faces closest to `to`.
    agreement: &mut dyn FnMut(usize, usize) -> f32,
) -> Vec<(String, Vec<String>)> {
    let compatible = |a: usize, b: usize, min_sim: f32| {
        graph.may_be_same(a, b) && graph.shared_photos(a, b) == 0 && graph.sim(a, b) >= min_sim
    };
    let faces =
        |group: &[usize]| -> u64 { group.iter().map(|&m| graph.people[m].face_count).sum() };
    let mut group_of: Vec<usize> = (0..graph.people.len()).collect();
    let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, j, sim) in graph.similar_pairs(MERGE_SUGGESTION_MIN_SIMILARITY) {
        let (gi, gj) = (group_of[i], group_of[j]);
        if gi == gj || !compatible(i, j, MERGE_SUGGESTION_MIN_SIMILARITY) {
            continue;
        }
        let left = members.get(&gi).cloned().unwrap_or_else(|| vec![i]);
        let right = members.get(&gj).cloned().unwrap_or_else(|| vec![j]);
        let small = faces(&left).min(faces(&right)) <= AUTO_MERGE_SMALL_GROUP_FACES;
        // Agreement is measured from the side that would join: for a small group, its member in
        // this pair; otherwise the person with fewer faces.
        let (from, to) = if small {
            if faces(&left) <= faces(&right) {
                (i, j)
            } else {
                (j, i)
            }
        } else if graph.people[i].face_count <= graph.people[j].face_count {
            (i, j)
        } else {
            (j, i)
        };
        let clear = sim >= AUTO_MERGE_MIN_SIMILARITY || {
            let agree = agreement(from, to);
            (sim >= AUTO_MERGE_AGREEMENT_SIMILARITY && agree >= AUTO_MERGE_MIN_AGREEMENT)
                || (small && agree >= AUTO_MERGE_SMALL_MIN_AGREEMENT)
        };
        if !clear {
            continue;
        }
        // A small group is judged by the person its faces point to, but only when that is the
        // other side's main (largest) person: a link through another small group is a chain.
        let main_of = |group: &[usize]| {
            group
                .iter()
                .copied()
                .max_by_key(|&m| graph.people[m].face_count)
        };
        let points_at_main = if faces(&left) <= faces(&right) {
            main_of(&right) == Some(j)
        } else {
            main_of(&left) == Some(i)
        };
        let group_min = if small && points_at_main {
            f32::NEG_INFINITY
        } else {
            AUTO_MERGE_GROUP_MIN_SIMILARITY
        };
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
    let (graph, _) = PeopleGraph::shared(&state).await?;
    let faces = Arc::clone(state.ai.faces_index());
    let items = tokio::task::spawn_blocking(move || {
        let Some(t) = graph.people.iter().position(|p| p.id == person_id) else {
            return Vec::new();
        };
        let target = &graph.people[t];
        let mut agreement = Agreement::new(&graph, &faces);
        let mut out: Vec<PersonMergeSuggestion> = (0..graph.people.len())
            .filter(|&i| i != t)
            .filter(|&i| {
                let name = name_key(graph.people[i].name.as_deref());
                name.is_none() || name == name_key(target.name.as_deref())
            })
            .filter(|&i| graph.may_be_same(t, i) && graph.shared_ok(t, i))
            .filter_map(|i| {
                let similarity = graph.sim(t, i);
                (similarity >= LOOKALIKE_MIN_SIMILARITY).then_some((i, similarity))
            })
            .map(|(i, similarity)| PersonMergeSuggestion {
                keep: target.clone(),
                merge: graph.people[i].clone(),
                similarity,
                confidence: agreement.towards(i, t),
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

    fn graph(people: Vec<(PersonSummary, Vec<f32>)>) -> PeopleGraph {
        let (people, centroids): (Vec<_>, Vec<_>) = people.into_iter().unzip();
        let n = people.len();
        PeopleGraph {
            samples: vec![Vec::new(); n],
            people,
            centroids,
            shared: HashMap::new(),
            dismissed: HashSet::new(),
            faces_of: vec![RoaringBitmap::new(); n],
            owner_of: HashMap::new(),
            unassigned: RoaringBitmap::new(),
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
    fn chains_and_dismissed_pairs_never_merge() {
        // A-C and C-B are ~0.8 alike (37 degrees apart) but A-B only ~0.3 (74 degrees).
        let g = graph(vec![
            (person("a", None, 10), at(0.0)),
            (person("b", None, 9), at(74.0)),
            (person("c", None, 3), at(37.0)),
        ]);
        let groups = ids(&plan_auto_merges(&g, &mut |_, _| 0.0));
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
        assert_eq!(plan_auto_merges(&g, &mut |_, _| 0.0).len(), 1);
        g.dismissed.insert(("d".to_string(), "e".to_string()));
        assert!(plan_auto_merges(&g, &mut |_, _| 0.0).is_empty());

        // Differently named people never merge, even when identical.
        let g = graph(vec![
            (person("f", Some("Ann"), 5), at(0.0)),
            (person("g", Some("Bea"), 5), at(0.0)),
        ]);
        assert!(plan_auto_merges(&g, &mut |_, _| 0.0).is_empty());

        // The same name typed differently is the same name.
        let g = graph(vec![
            (person("h", Some("Ann"), 5), at(0.0)),
            (person("i", Some(" ann "), 5), at(0.0)),
        ]);
        assert!(g.may_be_same(0, 1));
        assert_eq!(ids(&plan_auto_merges(&g, &mut |_, _| 0.0)), [["h", "i"]]);
    }

    #[test]
    fn merges_less_alike_groups_only_when_their_faces_agree_and_never_seen_together() {
        // ~0.64 alike (50 degrees): only merged when the smaller group's faces point the same way.
        let g = graph(vec![
            (person("a", None, 40), at(0.0)),
            (person("b", None, 4), at(50.0)),
        ]);
        assert!(plan_auto_merges(&g, &mut |_, _| 0.3).is_empty());
        assert_eq!(ids(&plan_auto_merges(&g, &mut |_, _| 0.8)), [["a", "b"]]);

        // A small group merges at lower similarity when its faces agree; a large one doesn't.
        let g = graph(vec![
            (person("e", None, 40), at(0.0)),
            (person("f", None, 3), at(58.0)),
        ]);
        assert_eq!(ids(&plan_auto_merges(&g, &mut |_, _| 0.7)), [["e", "f"]]);
        let g = graph(vec![
            (person("e", None, 40), at(0.0)),
            (person("f", None, 30), at(58.0)),
        ]);
        assert!(plan_auto_merges(&g, &mut |_, _| 0.7).is_empty());

        // Seen together in a photo: never merged automatically, however alike (one stray
        // shared photo still lets the pair be suggested to the user).
        let mut g = graph(vec![
            (person("c", None, 40), at(0.0)),
            (person("d", None, 30), at(3.0)),
        ]);
        assert_eq!(ids(&plan_auto_merges(&g, &mut |_, _| 1.0)), [["c", "d"]]);
        g.shared.insert((0, 1), 1);
        assert!(g.shared_ok(0, 1));
        assert!(plan_auto_merges(&g, &mut |_, _| 1.0).is_empty());
        g.shared.insert((0, 1), 2);
        assert!(!g.shared_ok(0, 1));
        assert!(plan_auto_merges(&g, &mut |_, _| 1.0).is_empty());
        // Suggestions for big groups tolerate 2% of the smaller one's faces.
        let mut g = graph(vec![
            (person("c", None, 900), at(0.0)),
            (person("d", None, 500), at(3.0)),
        ]);
        g.shared.insert((0, 1), 10);
        assert!(g.shared_ok(0, 1));
        g.shared.insert((0, 1), 11);
        assert!(!g.shared_ok(0, 1));
    }
}
