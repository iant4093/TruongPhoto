use crate::vector::l2_normalize;
use rayon::prelude::*;
use std::collections::HashMap;

/// Default Stage 1 cosine similarity threshold for matching a face to existing named people.
pub const DEFAULT_FACE_MATCH_THRESHOLD: f32 = 0.52;

/// Default Stage 2 Chinese Whispers edge similarity threshold for clustering unassigned faces.
pub const DEFAULT_CW_SIM_THRESHOLD: f32 = 0.55;

#[inline]
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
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

/// A face counts as a neighbour vote for its person when at least this similar to the face
/// being matched (the same bar the people merge uses for "this face is closest to them").
pub const DEFAULT_NEIGHBOUR_FACE_SIMILARITY: f32 = 0.45;
/// One neighbour this similar is enough on its own (two faces this alike are the same person).
pub const STRONG_NEIGHBOUR_FACE_SIMILARITY: f32 = 0.60;
/// Nearest faces looked at when voting.
pub const NEIGHBOUR_VOTE_K: usize = 20;

/// One of the nearest already-assigned faces to the face being matched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceNeighbour<'a> {
    pub person_id: &'a str,
    pub similarity: f32,
    /// The neighbour is in the same photo as the face being matched.
    pub same_photo: bool,
}

/// Nearest-faces vote: the person most of the face's close neighbours belong to.
///
/// Comparing with individual faces (not one average face per person) recognises another look
/// of someone already known, such as a profile or glasses. Only neighbours at least
/// `min_similarity` alike vote. The winner needs at least two votes (or one at
/// [`STRONG_NEIGHBOUR_FACE_SIMILARITY`]), at least twice the votes of the runner-up, and no
/// voting face in the same photo (one person is never twice in one photo). Returns `None` when
/// the vote isn't clear, so the caller falls back to the average-face match.
pub fn vote_face_neighbours<'a>(
    neighbours: &[FaceNeighbour<'a>],
    min_similarity: f32,
) -> Option<&'a str> {
    // person -> (votes, best similarity, any vote from the same photo)
    let mut tally: HashMap<&'a str, (u32, f32, bool)> = HashMap::new();
    for n in neighbours {
        if n.similarity.is_nan() || n.similarity < min_similarity {
            continue;
        }
        let entry = tally.entry(n.person_id).or_insert((0, f32::MIN, false));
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
    let runner_up = ranked.get(1).map_or(0, |r| r.1 .0);
    let enough = votes >= 2 || best >= STRONG_NEIGHBOUR_FACE_SIMILARITY;
    (enough && votes >= runner_up.saturating_mul(2) && !same_photo).then_some(winner)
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
    let n = nodes.len();
    if n == 0 || min_cluster_size == 0 {
        return Vec::new();
    }

    const KNN_K: usize = 32;
    let norm_vecs: Vec<Vec<f32>> = nodes.iter().map(|(_, v)| l2_normalize(v)).collect();

    // Build top-K neighbors per node above sim_threshold in parallel, then symmetrize deterministically.
    let per_node_neighbors: Vec<Vec<(usize, f32)>> = (0..n)
        .into_par_iter()
        .map(|i| {
            let vi = &norm_vecs[i];
            let mut candidates: Vec<(usize, f32)> = Vec::new();
            for (j, vj) in norm_vecs.iter().enumerate() {
                if i == j {
                    continue;
                }
                let sim: f32 = vi.iter().zip(vj.iter()).map(|(&a, &b)| a * b).sum();
                if sim >= sim_threshold {
                    candidates.push((j, sim));
                }
            }
            candidates.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            candidates.truncate(KNN_K);
            candidates
        })
        .collect();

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
mod vote_tests {
    use super::*;

    fn n(person_id: &str, similarity: f32) -> FaceNeighbour<'_> {
        FaceNeighbour {
            person_id,
            similarity,
            same_photo: false,
        }
    }

    const MIN: f32 = DEFAULT_NEIGHBOUR_FACE_SIMILARITY;

    #[test]
    fn two_close_faces_of_one_person_win() {
        let v = [n("ann", 0.5), n("ann", 0.48), n("bea", 0.3), n("cat", 0.2)];
        assert_eq!(vote_face_neighbours(&v, MIN), Some("ann"));
    }

    #[test]
    fn a_single_face_needs_to_be_very_alike() {
        assert_eq!(vote_face_neighbours(&[n("ann", 0.5)], MIN), None);
        assert_eq!(vote_face_neighbours(&[n("ann", 0.65)], MIN), Some("ann"));
        assert_eq!(vote_face_neighbours(&[], MIN), None);
        assert_eq!(
            vote_face_neighbours(&[n("ann", 0.44), n("ann", 0.4)], MIN),
            None
        );
    }

    #[test]
    fn needs_a_clear_majority() {
        let split = [n("ann", 0.6), n("ann", 0.5), n("bea", 0.55), n("bea", 0.5)];
        assert_eq!(vote_face_neighbours(&split, MIN), None);
        let close = [
            n("ann", 0.5),
            n("ann", 0.5),
            n("ann", 0.5),
            n("bea", 0.7),
            n("bea", 0.5),
        ];
        assert_eq!(vote_face_neighbours(&close, MIN), None);
        let clear = [
            n("ann", 0.5),
            n("ann", 0.5),
            n("ann", 0.5),
            n("ann", 0.5),
            n("bea", 0.7),
            n("bea", 0.5),
        ];
        assert_eq!(vote_face_neighbours(&clear, MIN), Some("ann"));
        // A strong single face doesn't beat one equally strong face of someone else.
        assert_eq!(
            vote_face_neighbours(&[n("ann", 0.7), n("bea", 0.65)], MIN),
            None
        );
    }

    #[test]
    fn never_joins_someone_already_in_the_same_photo() {
        let mut v = [n("ann", 0.7), n("ann", 0.6), n("ann", 0.55)];
        assert_eq!(vote_face_neighbours(&v, MIN), Some("ann"));
        v[2].same_photo = true;
        assert_eq!(vote_face_neighbours(&v, MIN), None);
    }
}
