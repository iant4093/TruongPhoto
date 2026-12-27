//! Compare normalized face vectors in small blocks. Each worker holds one
//! query block, one candidate block and their scores, never an N-by-N matrix.
use crate::vector::flat_store::dot_f32;
use ndarray::ArrayView2;
use rayon::prelude::*;
use std::ops::Range;

const DIM: usize = 512;
const QUERY_ROWS: usize = 128;
const COLUMNS: usize = 512;
pub const EXACT_FACE_LIMIT: usize = 32_768;

type Row = Vec<(usize, f32)>;

pub struct FaceComparisons<'a> {
    vectors: Vec<&'a [f32]>,
}

fn trim(row: &mut Row, limit: usize) {
    let strongest =
        |a: &(usize, f32), b: &(usize, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
    if row.len() > limit {
        row.select_nth_unstable_by(limit, strongest);
        row.truncate(limit);
    }
}

fn pack(rows: &[&[f32]], out: &mut Vec<f32>) {
    out.clear();
    for v in rows {
        out.extend_from_slice(v);
    }
}

impl<'a> FaceComparisons<'a> {
    /// Small groups use the scalar path. Large collections use the
    /// neighbor index so a full pass does not grow quadratically.
    pub fn new(vectors: impl ExactSizeIterator<Item = &'a [f32]>) -> Option<Self> {
        if !(512..=EXACT_FACE_LIMIT).contains(&vectors.len()) {
            return None;
        }
        let vectors: Vec<_> = vectors.collect();
        if vectors.iter().any(|v| v.len() != DIM) {
            return None;
        }
        Some(Self { vectors })
    }

    /// Return at most `limit` valid neighbors per requested row. A review
    /// can skip the lower triangle. Clustering needs both directions.
    pub fn nearest_until(
        &self,
        range: Range<usize>,
        minimum: f32,
        limit: usize,
        upper_only: bool,
        accept: impl Fn(usize, usize) -> bool + Sync,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<Row>> {
        if cancelled() {
            return None;
        }
        let start = range.start;
        let queries = self.vectors.get(range)?;
        if limit == 0 {
            return Some(vec![Vec::new(); queries.len()]);
        }
        let batches = crate::bounded_compute(|| {
            queries
                .par_chunks(QUERY_ROWS)
                .enumerate()
                .map(|(chunk, left)| {
                    if cancelled() {
                        return None;
                    }
                    let base = start + chunk * QUERY_ROWS;
                    let offset = if upper_only { base } else { 0 };
                    let mut rows = vec![Row::new(); left.len()];
                    let mut a = Vec::with_capacity(left.len() * DIM);
                    let mut b = Vec::with_capacity(COLUMNS * DIM);
                    pack(left, &mut a);
                    let lhs = ArrayView2::from_shape((left.len(), DIM), &a).ok()?;
                    for (block, right) in self.vectors[offset..].chunks(COLUMNS).enumerate() {
                        if cancelled() {
                            return None;
                        }
                        let first = offset + block * COLUMNS;
                        pack(right, &mut b);
                        let rhs = ArrayView2::from_shape((right.len(), DIM), &b).ok()?;
                        let scores = lhs.dot(&rhs.t());
                        for (r, values) in scores.outer_iter().enumerate() {
                            let i = base + r;
                            let skip = if upper_only {
                                (i + 1).saturating_sub(first)
                            } else {
                                0
                            };
                            let row = &mut rows[r];
                            for (c, &score) in values.iter().enumerate().skip(skip) {
                                let j = first + c;
                                // SIMD backends can round differently. Keep a
                                // margin at the cutoff, then re-score from the
                                // originals before any decision or tie-break.
                                if score < minimum - 0.0001 || i == j {
                                    continue;
                                }
                                let exact = dot_f32(left[r], right[c]);
                                if exact >= minimum && accept(i, j) {
                                    row.push((j, exact));
                                    if row.len() >= limit.saturating_mul(2) {
                                        trim(row, limit);
                                    }
                                }
                            }
                        }
                    }
                    for row in &mut rows {
                        trim(row, limit);
                        row.sort_unstable_by_key(|p| p.0);
                    }
                    Some(rows)
                })
                .collect::<Option<Vec<_>>>()
        })?;
        (!cancelled()).then(|| batches.into_iter().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn tiled_scores_match_direct_scans_across_boundaries() {
        // Dense ties, partial blocks, exclusions and scores near the cutoff.
        let vectors: Vec<_> = (0..783)
            .map(|i| {
                let t = (i % 15) as f32 * 0.11;
                let mut row = vec![0.; DIM];
                row[0] = t.cos();
                row[DIM - 1] = t.sin();
                row
            })
            .collect();
        let ranked = FaceComparisons::new(vectors.iter().map(Vec::as_slice)).unwrap();
        let accepted = |a: usize, b: usize| a % 9 != b % 9;
        for upper in [true, false] {
            let range = 123..714;
            let minimum = dot_f32(&vectors[0], &vectors[8]);
            let rows = ranked
                .nearest_until(range.clone(), minimum, 12, upper, accepted, &|| false)
                .unwrap();
            assert_eq!(rows.len(), range.len());
            for i in [123, 250, 251, 511, 512, 639, 713] {
                let mut expected: Row = vectors
                    .iter()
                    .enumerate()
                    .filter_map(|(j, v)| {
                        let sim = dot_f32(&vectors[i], v);
                        (accepted(i, j) && (!upper || j > i) && sim >= minimum).then_some((j, sim))
                    })
                    .collect();
                expected.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                expected.truncate(12);
                expected.sort_by_key(|p| p.0);
                assert_eq!(rows[i - range.start], expected);
            }
        }
        let calls = AtomicUsize::new(0);
        let stopped = ranked.nearest_until(0..783, 0.5, 8, false, accepted, &|| {
            calls.fetch_add(1, Ordering::Relaxed) > 3
        });
        assert!(stopped.is_none());
    }
}
