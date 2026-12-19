use crate::faces::MIN_SEED_FACE_QUALITY;
use crate::vector::{l2_normalize, HybridVectorIndex};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::collections::HashMap;

/// Default Stage 1 cosine similarity threshold for matching a face to existing named people.
pub const DEFAULT_FACE_MATCH_THRESHOLD: f32 = 0.52;

/// Default Stage 2 Chinese Whispers edge similarity threshold for clustering unassigned faces.
pub const DEFAULT_CW_SIM_THRESHOLD: f32 = 0.55;

/// Cosine similarity of two vectors (0 when their lengths differ or either is zero).
#[inline]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = (na * nb).sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom) as f32
    }
}

/// Stage 1 incremental match: compares `embedding` against existing person centroids
/// and returns the highest-scoring `(person_id, similarity)` meeting `threshold`.
pub fn match_face_to_centroids(
    embedding: &[f32],
    centroids: &[(String, Vec<f32>)],
    threshold: f32,
) -> Option<(String, f32)> {
    let mut best: Option<(String, f32)> = None;
    for (person_id, centroid) in centroids {
        let sim = cosine_similarity(embedding, centroid);
        if sim >= threshold {
            let replace = match &best {
                Some((best_id, best_sim)) => {
                    sim > *best_sim || (sim == *best_sim && person_id < best_id)
                }
                None => true,
            };
            if replace {
                best = Some((person_id.clone(), sim));
            }
        }
    }
    best
}

/// A neighbouring face counts in the nearest-faces vote when at least this similar to the face
/// being matched. Face to face, which is stricter than face to an average face
/// (siblings and look-alikes often score in the 0.45..0.5 range).
pub const NEIGHBOUR_VOTE_MIN_SIMILARITY: f32 = 0.50;
/// One neighbour this similar is enough on its own (two faces this alike are the same person).
pub const STRONG_NEIGHBOUR_FACE_SIMILARITY: f32 = 0.60;
/// The winner of the vote must also be at least this similar to the face's average face, so a
/// few wrongly assigned faces can't pull in someone who looks different overall.
pub const NEIGHBOUR_VOTE_MIN_CENTROID_SIMILARITY: f32 = 0.42;
/// Nearest faces looked at when voting.
pub const NEIGHBOUR_VOTE_K: usize = 20;

/// One of the nearest faces to the face being matched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceNeighbour<'a> {
    /// The person the neighbour votes for. `None` for a face that may not vote (not assigned
    /// to anyone, or too poor a face to trust): it counts as an unknown competitor instead.
    pub person_id: Option<&'a str>,
    pub similarity: f32,
    /// The neighbour is in the same photo as the face being matched.
    pub same_photo: bool,
}

impl<'a> FaceNeighbour<'a> {
    /// A neighbour face of `person_id` (`None`: unassigned). Faces below
    /// [`MIN_SEED_FACE_QUALITY`] (side profiles, tiny or blurry faces) don't vote for their
    /// person and count as unknown; `quality` is `None` for faces from before quality scoring.
    pub fn new(
        person_id: Option<&'a str>,
        quality: Option<f32>,
        similarity: f32,
        same_photo: bool,
    ) -> Self {
        let trusted = quality.is_none_or(|q| q >= MIN_SEED_FACE_QUALITY);
        Self {
            person_id: person_id.filter(|_| trusted),
            similarity,
            same_photo,
        }
    }
}

/// Nearest-faces vote: the person most of the face's close neighbours belong to.
///
/// Comparing with individual faces (not one average face per person) recognises another look
/// of someone already known, such as a profile or glasses. Only neighbours at least
/// [`NEIGHBOUR_VOTE_MIN_SIMILARITY`] alike count. The winner needs at least two votes (or one at
/// [`STRONG_NEIGHBOUR_FACE_SIMILARITY`]), at least twice the votes of the runner-up and of the
/// unknown faces (unassigned or poor faces, which may be someone not named yet), no voting face
/// in the same photo (one person is never twice in one photo), and its average face must be at
/// least [`NEIGHBOUR_VOTE_MIN_CENTROID_SIMILARITY`] alike (`centroid_similarity`: the face's
/// similarity to a person's average face, `None` when unknown). Returns `None` when the vote
/// isn't clear, so the caller falls back to the average-face match.
pub fn vote_face_neighbours<'a>(
    neighbours: &[FaceNeighbour<'a>],
    centroid_similarity: impl Fn(&str) -> Option<f32>,
) -> Option<&'a str> {
    // person -> (votes, best similarity, any vote from the same photo)
    let mut tally: HashMap<&'a str, (u32, f32, bool)> = HashMap::new();
    let mut unknown = 0u32;
    for n in neighbours {
        if n.similarity.is_nan() || n.similarity < NEIGHBOUR_VOTE_MIN_SIMILARITY {
            continue;
        }
        let Some(person_id) = n.person_id else {
            unknown += 1;
            continue;
        };
        let entry = tally.entry(person_id).or_insert((0, f32::MIN, false));
        entry.0 += 1;
        entry.1 = entry.1.max(n.similarity);
        entry.2 |= n.same_photo;
    }
    let mut ranked: Vec<(&'a str, (u32, f32, bool))> = tally.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1 .0
            .cmp(&a.1 .0)
            .then_with(|| b.1 .1.total_cmp(&a.1 .1))
            .then_with(|| a.0.cmp(b.0))
    });
    let (winner, (votes, best, same_photo)) = *ranked.first()?;
    let runner_up = ranked.get(1).map_or(0, |r| r.1 .0).max(unknown);
    let enough = votes >= 2 || best >= STRONG_NEIGHBOUR_FACE_SIMILARITY;
    if !enough || votes < runner_up.saturating_mul(2) || same_photo {
        return None;
    }
    centroid_similarity(winner)
        .is_some_and(|s| s >= NEIGHBOUR_VOTE_MIN_CENTROID_SIMILARITY)
        .then_some(winner)
}

/// Computes the updated L2-normalized running centroid after adding `new_emb`
/// to a centroid that currently averages `count` embeddings.
pub fn update_running_centroid(centroid: &[f32], count: u64, new_emb: &[f32]) -> Vec<f32> {
    if centroid.is_empty() || count == 0 {
        return l2_normalize(new_emb);
    }
    if centroid.len() != new_emb.len() {
        return l2_normalize(new_emb);
    }
    let c = count as f32;
    let denom = c + 1.0;
    let avg: Vec<f32> = centroid
        .iter()
        .zip(new_emb.iter())
        .map(|(&old, &new)| (old * c + new) / denom)
        .collect();
    l2_normalize(&avg)
}

/// Encodes a float32 centroid slice as little-endian bytes (`person_centroids.centroid_blob`).
pub fn encode_centroid_le(centroid: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(centroid.len() * 4);
    for &val in centroid {
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

/// Decodes a little-endian float32 centroid blob, returning `None` if malformed or empty.
pub fn decode_centroid_le(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(
        bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    )
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() % (upper as u64)) as usize
        }
    }
}

/// Neighbours kept per face in the Chinese Whispers graph.
pub const CW_KNN_K: usize = 32;

/// Stage 2 batch clustering: builds a sparse `k = 32` undirected cosine similarity graph
/// (`>= sim_threshold`) and runs 20 deterministic-shuffled Chinese Whispers iterations.
///
/// Returns clusters of original node IDs with `cluster.len() >= min_cluster_size`.
pub fn chinese_whispers_cluster(
    nodes: &[(u32, Vec<f32>)],
    sim_threshold: f32,
    min_cluster_size: usize,
    seed: u64,
) -> Vec<Vec<u32>> {
    chinese_whispers_cluster_in_photos(nodes, None, sim_threshold, min_cluster_size, seed)
}

/// [`chinese_whispers_cluster`] that knows the photo (asset id) of each node, `photos[i]` for
/// `nodes[i]`: two faces in one photo are two different people, so they are never linked.
pub fn chinese_whispers_cluster_in_photos(
    nodes: &[(u32, Vec<f32>)],
    photos: Option<&[String]>,
    sim_threshold: f32,
    min_cluster_size: usize,
    seed: u64,
) -> Vec<Vec<u32>> {
    let norm_vecs: Vec<Vec<f32>> = nodes.iter().map(|(_, v)| l2_normalize(v)).collect();
    // Compares every pair: fine for a few thousand faces; larger sets should pass neighbours
    // from a vector index to [`chinese_whispers_cluster_with`].
    chinese_whispers_cluster_with(nodes, photos, sim_threshold, min_cluster_size, seed, |i| {
        let vi = &norm_vecs[i];
        norm_vecs
            .iter()
            .enumerate()
            .map(|(j, vj)| (j, vi.iter().zip(vj.iter()).map(|(&a, &b)| a * b).sum()))
            .filter(|&(_, sim): &(usize, f32)| sim >= sim_threshold)
            .collect()
    })
}

/// [`chinese_whispers_cluster`] for large sets: each face's neighbours come from `index` (which
/// holds every node's vector under its id), searched only among the nodes, instead of comparing
/// every pair.
pub fn chinese_whispers_cluster_indexed(
    nodes: &[(u32, Vec<f32>)],
    index: &HybridVectorIndex,
    sim_threshold: f32,
    min_cluster_size: usize,
    seed: u64,
) -> Vec<Vec<u32>> {
    chinese_whispers_cluster_indexed_in_photos(
        nodes,
        None,
        index,
        sim_threshold,
        min_cluster_size,
        seed,
    )
}

/// [`chinese_whispers_cluster_indexed`] that never links two faces of one photo (see
/// [`chinese_whispers_cluster_in_photos`]).
pub fn chinese_whispers_cluster_indexed_in_photos(
    nodes: &[(u32, Vec<f32>)],
    photos: Option<&[String]>,
    index: &HybridVectorIndex,
    sim_threshold: f32,
    min_cluster_size: usize,
    seed: u64,
) -> Vec<Vec<u32>> {
    let allowed: RoaringBitmap = nodes.iter().map(|&(vid, _)| vid).collect();
    let position: HashMap<u32, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, &(vid, _))| (vid, i))
        .collect();
    chinese_whispers_cluster_with(nodes, photos, sim_threshold, min_cluster_size, seed, |i| {
        index
            .search_approx(&nodes[i].1, &allowed, CW_KNN_K + 1)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(vid, sim)| position.get(&vid).map(|&j| (j, sim)))
            .collect()
    })
}

/// [`chinese_whispers_cluster`] with the candidate neighbours of node `i` (as `(node index,
/// cosine similarity)`) supplied by `neighbours`, e.g. from a vector index. Candidates that are
/// `i` itself, in the same photo as `i` (when `photos` is given) or below `sim_threshold` are
/// dropped and the best [`CW_KNN_K`] kept. The graph is built on the shared background pool.
pub fn chinese_whispers_cluster_with(
    nodes: &[(u32, Vec<f32>)],
    photos: Option<&[String]>,
    sim_threshold: f32,
    min_cluster_size: usize,
    seed: u64,
    neighbours: impl Fn(usize) -> Vec<(usize, f32)> + Sync,
) -> Vec<Vec<u32>> {
    let n = nodes.len();
    if n == 0 || min_cluster_size == 0 {
        return Vec::new();
    }
    let photos = photos.filter(|p| p.len() == n);
    let same_photo = |i: usize, j: usize| photos.is_some_and(|p| p[i] == p[j]);

    // Build top-K neighbors per node above sim_threshold in parallel, then symmetrize deterministically.
    let per_node_neighbors: Vec<Vec<(usize, f32)>> =
        crate::ort_runtime::run_on_background_pool(|| {
            (0..n)
                .into_par_iter()
                .map(|i| {
                    let mut candidates: Vec<(usize, f32)> = neighbours(i)
                        .into_iter()
                        .filter(|&(j, sim)| {
                            j != i && j < n && sim >= sim_threshold && !same_photo(i, j)
                        })
                        .collect();
                    candidates
                        .sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    candidates.truncate(CW_KNN_K);
                    candidates
                })
                .collect()
        });

    let mut adj_maps: Vec<HashMap<usize, f32>> = vec![HashMap::new(); n];
    for (i, candidates) in per_node_neighbors.into_iter().enumerate() {
        for (j, sim) in candidates {
            adj_maps[i].insert(j, sim);
            adj_maps[j].insert(i, sim);
        }
    }

    let adj: Vec<Vec<(usize, f32)>> = adj_maps
        .into_iter()
        .map(|m| {
            let mut v: Vec<(usize, f32)> = m.into_iter().collect();
            v.sort_unstable_by_key(|&(nbr, _)| nbr);
            v
        })
        .collect();

    // Faces in the same photo are different people, so they never take each other's label,
    // also not through faces in other photos. Labels start unique and every change keeps that.
    let photo_mates: Vec<Vec<usize>> = match photos {
        Some(p) => {
            let mut by_photo: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, photo) in p.iter().enumerate() {
                by_photo.entry(photo.as_str()).or_default().push(i);
            }
            (0..n)
                .map(|i| {
                    by_photo[p[i].as_str()]
                        .iter()
                        .copied()
                        .filter(|&j| j != i)
                        .collect()
                })
                .collect()
        }
        None => vec![Vec::new(); n],
    };

    let mut labels: Vec<usize> = (0..n).collect();
    let mut order: Vec<usize> = (0..n).collect();
    let mut rng = SplitMix64(seed);

    for _iter in 0..20 {
        // Fisher-Yates shuffle
        for i in (1..n).rev() {
            let j = rng.gen_range(i + 1);
            order.swap(i, j);
        }

        let mut changed = false;
        for &u in &order {
            if adj[u].is_empty() {
                continue;
            }
            let mut weights: HashMap<usize, f32> = HashMap::new();
            for &(v, w) in &adj[u] {
                *weights.entry(labels[v]).or_insert(0.0) += w;
            }
            for &m in &photo_mates[u] {
                weights.remove(&labels[m]);
            }
            let mut best_label = labels[u];
            let mut best_weight = f32::NEG_INFINITY;
            for (lbl, w) in weights {
                if w > best_weight || (w == best_weight && lbl < best_label) {
                    best_weight = w;
                    best_label = lbl;
                }
            }
            if best_label != labels[u] {
                labels[u] = best_label;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut groups: HashMap<usize, Vec<u32>> = HashMap::new();
    for (idx, &lbl) in labels.iter().enumerate() {
        groups.entry(lbl).or_default().push(nodes[idx].0);
    }

    let mut clusters: Vec<Vec<u32>> = groups
        .into_values()
        .filter(|c| c.len() >= min_cluster_size)
        .map(|mut c| {
            c.sort_unstable();
            c
        })
        .collect();

    clusters.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a[0].cmp(&b[0])));
    clusters
}

#[cfg(test)]
mod photo_tests {
    use super::*;

    #[test]
    fn two_faces_of_one_photo_are_never_linked() {
        // Twins in one photo: very alike, but two people.
        let mut a = vec![0.0f32; 8];
        a[0] = 1.0;
        let mut b = a.clone();
        b[1] = 0.05;
        let nodes = vec![(1, a), (2, b)];
        let photos = vec!["photo-1".to_string(), "photo-1".to_string()];
        assert_eq!(
            chinese_whispers_cluster(&nodes, DEFAULT_CW_SIM_THRESHOLD, 2, 1),
            vec![vec![1, 2]]
        );
        assert!(chinese_whispers_cluster_in_photos(
            &nodes,
            Some(&photos),
            DEFAULT_CW_SIM_THRESHOLD,
            2,
            1
        )
        .is_empty());
        // In different photos they are linked as before.
        let photos = vec!["photo-1".to_string(), "photo-2".to_string()];
        assert_eq!(
            chinese_whispers_cluster_in_photos(
                &nodes,
                Some(&photos),
                DEFAULT_CW_SIM_THRESHOLD,
                2,
                1
            ),
            vec![vec![1, 2]]
        );
    }

    #[test]
    fn twins_in_one_photo_stay_apart_through_a_third_face() {
        // A and B together in photo 1; C (alike to both) alone in photo 2. C may join one of
        // them, never both.
        let mut a = vec![0.0f32; 8];
        a[0] = 1.0;
        let mut b = a.clone();
        b[1] = 0.05;
        let mut c = a.clone();
        c[1] = 0.025;
        let nodes = vec![(1, a), (2, b), (3, c)];
        let photos = vec![
            "photo-1".to_string(),
            "photo-1".to_string(),
            "photo-2".to_string(),
        ];
        for seed in 0..20 {
            let clusters = chinese_whispers_cluster_in_photos(
                &nodes,
                Some(&photos),
                DEFAULT_CW_SIM_THRESHOLD,
                2,
                seed,
            );
            for cluster in &clusters {
                assert!(
                    !(cluster.contains(&1) && cluster.contains(&2)),
                    "seed {seed}: {clusters:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod vote_tests {
    use super::*;

    fn n(person_id: &str, similarity: f32) -> FaceNeighbour<'_> {
        FaceNeighbour::new(Some(person_id), None, similarity, false)
    }

    fn unknown(similarity: f32) -> FaceNeighbour<'static> {
        FaceNeighbour::new(None, None, similarity, false)
    }

    /// Every person's average face is a good match.
    fn ok(_: &str) -> Option<f32> {
        Some(0.6)
    }

    #[test]
    fn two_close_faces_of_one_person_win() {
        let v = [n("ann", 0.55), n("ann", 0.52), n("bea", 0.3), n("cat", 0.2)];
        assert_eq!(vote_face_neighbours(&v, ok), Some("ann"));
    }

    #[test]
    fn a_single_face_needs_to_be_very_alike() {
        assert_eq!(vote_face_neighbours(&[n("ann", 0.55)], ok), None);
        assert_eq!(vote_face_neighbours(&[n("ann", 0.65)], ok), Some("ann"));
        assert_eq!(vote_face_neighbours(&[], ok), None);
        // Face-vs-face below the bar (a sibling's likeness) doesn't vote.
        assert_eq!(
            vote_face_neighbours(&[n("ann", 0.49), n("ann", 0.47)], ok),
            None
        );
    }

    #[test]
    fn needs_a_clear_majority() {
        let split = [
            n("ann", 0.6),
            n("ann", 0.55),
            n("bea", 0.55),
            n("bea", 0.52),
        ];
        assert_eq!(vote_face_neighbours(&split, ok), None);
        let close = [
            n("ann", 0.55),
            n("ann", 0.55),
            n("ann", 0.55),
            n("bea", 0.7),
            n("bea", 0.55),
        ];
        assert_eq!(vote_face_neighbours(&close, ok), None);
        let clear = [
            n("ann", 0.55),
            n("ann", 0.55),
            n("ann", 0.55),
            n("ann", 0.55),
            n("bea", 0.7),
            n("bea", 0.55),
        ];
        assert_eq!(vote_face_neighbours(&clear, ok), Some("ann"));
        // A strong single face doesn't beat one equally strong face of someone else.
        assert_eq!(
            vote_face_neighbours(&[n("ann", 0.7), n("bea", 0.65)], ok),
            None
        );
    }

    #[test]
    fn never_joins_someone_already_in_the_same_photo() {
        let mut v = [n("ann", 0.7), n("ann", 0.6), n("ann", 0.55)];
        assert_eq!(vote_face_neighbours(&v, ok), Some("ann"));
        v[2].same_photo = true;
        assert_eq!(vote_face_neighbours(&v, ok), None);
    }

    #[test]
    fn a_stray_lookalike_face_does_not_win() {
        // A sibling's face: one face of the known brother at 0.5, the rest of its close
        // neighbours are faces of the sibling nobody has named yet.
        let v = [
            unknown(0.66),
            n("ann", 0.5),
            unknown(0.6),
            unknown(0.58),
            unknown(0.4),
        ];
        assert_eq!(vote_face_neighbours(&v, ok), None);
        assert_eq!(vote_face_neighbours(&[n("ann", 0.5)], ok), None);
    }

    #[test]
    fn unknown_faces_compete_like_a_runner_up() {
        let mut v = vec![n("ann", 0.6), n("ann", 0.58), n("ann", 0.55)];
        assert_eq!(vote_face_neighbours(&v, ok), Some("ann"));
        v.push(unknown(0.55));
        assert_eq!(vote_face_neighbours(&v, ok), Some("ann"));
        v.push(unknown(0.52));
        // Three votes against two unknown faces is not a 2:1 majority.
        assert_eq!(vote_face_neighbours(&v, ok), None);
        // Unknown faces below the bar don't count.
        let w = [n("ann", 0.6), n("ann", 0.55), unknown(0.45), unknown(0.4)];
        assert_eq!(vote_face_neighbours(&w, ok), Some("ann"));
    }

    #[test]
    fn poor_faces_do_not_vote() {
        let poor = |s| FaceNeighbour::new(Some("ann"), Some(MIN_SEED_FACE_QUALITY - 0.1), s, false);
        assert_eq!(poor(0.7).person_id, None);
        assert_eq!(vote_face_neighbours(&[poor(0.7), poor(0.65)], ok), None);
        let good = FaceNeighbour::new(Some("ann"), Some(MIN_SEED_FACE_QUALITY), 0.7, false);
        assert_eq!(vote_face_neighbours(&[good], ok), Some("ann"));
        // A poor face of the winner still counts against it as an unknown face.
        assert_eq!(vote_face_neighbours(&[good, poor(0.65)], ok), None);
    }

    #[test]
    fn winner_must_match_its_average_face() {
        let v = [n("ann", 0.7), n("ann", 0.6), n("ann", 0.55)];
        assert_eq!(vote_face_neighbours(&v, |_| Some(0.41)), None);
        assert_eq!(vote_face_neighbours(&v, |_| None), None);
        assert_eq!(
            vote_face_neighbours(&v, |_| Some(NEIGHBOUR_VOTE_MIN_CENTROID_SIMILARITY)),
            Some("ann")
        );
    }
}
