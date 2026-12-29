use crate::vector::flat_store::{l2_normalize, top_k_sort, FlatReader, FlatVectorStore};
use crate::AiError;
use parking_lot::RwLock;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use truongphoto_core::PlannerMode;
use usearch::ffi::{IndexOptions, MetricKind, ScalarKind};
use usearch::Index;

/// Cardinality threshold below which exact parallel SIMD scan runs instead of HNSW.
pub const EXACT_SCAN_THRESHOLD: u64 = 35_000;

/// Delta index size threshold recommending compaction into the mmap-backed base `.usearch` file.
pub const DELTA_COMPACT_THRESHOLD: usize = 20_000;

/// Default HNSW expansion, including per-face neighbour lookups.
pub const HNSW_EF_SEARCH: usize = 256;

type RankedHits = Vec<(u32, f32)>;

/// Hybrid vector index combining:
/// - `FlatVectorStore` (`<name>.f16`): canonical mmap-backed `f16` vectors for exact SIMD scan & full recovery
/// - `base` (`<name>.usearch`): read-only `Index::view` mmap HNSW graph
/// - `delta_ids`: newer rows scored from the flat store, indexed for repeated face lookups
/// - `tombstones` (`<name>.tombstones.roar`): persistent `RoaringBitmap` of deleted vector IDs
pub struct HybridVectorIndex {
    dim: usize,
    base_path: PathBuf,
    tombstone_path: PathBuf,
    flat: Arc<FlatVectorStore>,
    // Publish or release both halves of the accelerator in one step. Flat
    // reads, profile review and recovery never require a resident graph.
    graph: RwLock<Option<Graph>>,
    // Rewrites below a rebuild's high-water mark cannot be picked up by
    // the appended-ID filter. Only publish if no such write intervened.
    rewrite_epoch: AtomicU64,
    tombstones: RwLock<RoaringBitmap>,
}

struct Graph {
    base: Option<Index>,
    // Interactive searches scan just these rows in the flat store. A
    // neighbour graph pays off when grouping many faces in one batch.
    delta: Option<Index>,
    delta_ids: RoaringBitmap,
}

impl Graph {
    fn insert(&mut self, id: u32, vector: &[f32]) -> Result<(), AiError> {
        if let Some(delta) = &self.delta {
            if self.delta_ids.contains(id) {
                delta
                    .remove(u64::from(id))
                    .map_err(|e| AiError::VectorIndex(format!("delta replace: {e}")))?;
            }
            if delta.size() >= delta.capacity() {
                let capacity = delta.capacity().saturating_mul(2).max(1024);
                delta
                    .reserve(capacity)
                    .map_err(|e| AiError::VectorIndex(format!("delta reserve: {e}")))?;
            }
            delta
                .add(u64::from(id), vector)
                .map_err(|e| AiError::VectorIndex(format!("delta add: {e}")))?;
        }
        self.delta_ids.insert(id);
        Ok(())
    }

    fn covers(&self, ids: &RoaringBitmap) -> bool {
        self.base.as_ref().is_some_and(|base| base.size() > 0) || ids.is_subset(&self.delta_ids)
    }
}

impl std::fmt::Debug for HybridVectorIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridVectorIndex")
            .field("dim", &self.dim)
            .field("base_path", &self.base_path)
            .field("flat_count", &self.flat.count())
            .field("has_base", &self.has_base())
            .field("delta_len", &self.delta_len())
            .field("tombstones", &self.tombstone_len())
            .finish()
    }
}

/// Read-only snapshot for an explicit health check. This does not build
/// a delta, load or repair HNSW, or keep a model/index resident afterwards.
pub struct VectorCoverage {
    flat: parking_lot::Mutex<FlatReader>,
    tombstones: RoaringBitmap,
}
impl VectorCoverage {
    pub fn open(dir: &Path, name: &str, dim: usize) -> Result<Option<Self>, AiError> {
        let path = dir.join(format!("{name}.f16"));
        if !path.try_exists()? {
            return Ok(None);
        }
        let flat = parking_lot::Mutex::new(FlatReader::open(&path, dim)?);
        let tombstones = load_id_set(&dir.join(format!("{name}.tombstones.roar")))?;
        Ok(Some(Self { flat, tombstones }))
    }
    pub fn has_embedding(&self, id: u32) -> std::io::Result<bool> {
        Ok(!self.tombstones.contains(id) && self.flat.lock().read(id, |_| ())?.is_some())
    }
    /// An absent slot, tombstone or zero row carries no evidence for a match.
    pub fn get_f32(&self, id: u32) -> std::io::Result<Option<Vec<f32>>> {
        use half::slice::HalfFloatSliceExt;
        if self.tombstones.contains(id) {
            return Ok(None);
        }
        self.flat.lock().read(id, |row| row.to_f32_vec())
    }
}

impl HybridVectorIndex {
    /// Opens (or initializes) a `HybridVectorIndex` in `dir` under stem `name`.
    pub fn open(dir: &Path, name: &str, dim: usize) -> Result<Self, AiError> {
        let index = Self::open_deferred(dir, name, dim)?;
        index.load_graph_until(false, &|| false)?;
        Ok(index)
    }

    /// Open the authoritative vectors and deletion list without mapping the
    /// derived graph or replaying thousands of HNSW inserts during startup.
    pub fn open_deferred(dir: &Path, name: &str, dim: usize) -> Result<Self, AiError> {
        std::fs::create_dir_all(dir)?;
        let flat_path = dir.join(format!("{name}.f16"));
        let base_path = dir.join(format!("{name}.usearch"));
        let tombstone_path = dir.join(format!("{name}.tombstones.roar"));

        let flat = Arc::new(FlatVectorStore::open(&flat_path, dim)?);
        // The tombstone list and HNSW base are derived data. If either was damaged (for example
        // by a power cut mid-write), carry on without it rather than fail to start: search falls
        // back to the exact scan, and which photos may be returned always comes from the database.
        let tombstones = load_id_set(&tombstone_path).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "vector tombstones unreadable; starting with none");
            RoaringBitmap::new()
        });
        Ok(Self {
            dim,
            base_path,
            tombstone_path,
            flat,
            graph: RwLock::new(None),
            rewrite_epoch: AtomicU64::new(0),
            tombstones: RwLock::new(tombstones),
        })
    }

    /// First use is serialized with journal writes. An interrupted replay
    /// drops its private graph without publishing partial search results.
    fn load_graph_until(
        &self,
        for_grouping: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), AiError> {
        if self.graph.read().is_some() {
            return Ok(());
        }
        let mut slot = self.graph.write();
        if slot.is_some() {
            return Ok(());
        }
        if cancelled() {
            return Err(AiError::Cancelled);
        }
        let count = self.flat.count();
        let (base, replaced) = if count > 0 && self.base_path.is_file() {
            let saved = load_id_set(&self.replaced_path()).and_then(|ids| {
                open_base_view(&self.base_path, self.dim).map(|view| (Some(view), ids))
            });
            match saved {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(error = %err, path = %self.base_path.display(),
                        "vector base index unreadable; it will be rebuilt");
                    let _ = std::fs::remove_file(&self.base_path);
                    (None, RoaringBitmap::new())
                }
            }
        } else {
            (None, RoaringBitmap::new())
        };
        // Reopening a saved graph after an idle release must not replay
        // thousands of HNSW insertions on the first photo search.
        let delta = (for_grouping || base.is_none())
            .then(|| create_rw_index(self.dim, 1024))
            .transpose()?;
        let mut graph = Graph {
            base,
            delta,
            delta_ids: RoaringBitmap::new(),
        };
        // A small face library may never reach the compaction threshold.
        // Only rebuild its in-memory graph for an actual grouping request.
        if graph.base.is_some() || (for_grouping && count < DELTA_COMPACT_THRESHOLD as u64) {
            let tombstones = self.tombstones.read();
            for key in 0..count {
                if key.is_multiple_of(128) && cancelled() {
                    return Err(AiError::Cancelled);
                }
                let id = key as u32;
                if tombstones.contains(id)
                    || (!replaced.contains(id)
                        && graph.base.as_ref().is_some_and(|b| b.contains(key)))
                {
                    continue;
                }
                if graph.delta.is_none() {
                    if self.flat.has_embedding(id) {
                        graph.delta_ids.insert(id);
                    }
                } else if let Some(vector) = self.flat.get_f32(id) {
                    graph.insert(id, &vector)?;
                }
            }
        }
        if cancelled() {
            return Err(AiError::Cancelled);
        }
        *slot = Some(graph);
        Ok(())
    }

    /// Only materialize a delta for an existing base. Initial imports can
    /// append directly to the flat store until the first compaction is due.
    pub fn prepare_updates(&self, cancelled: impl Fn() -> bool) -> Result<(), AiError> {
        if !self.graph_loaded() && self.base_path.is_file() {
            self.load_graph_until(false, &cancelled)?;
        }
        Ok(())
    }

    pub fn prepare_grouping(
        &self,
        allowed: &RoaringBitmap,
        cancelled: impl Fn() -> bool,
    ) -> Result<bool, AiError> {
        self.load_graph_until(true, &cancelled)?;
        let mut resident = self.graph.write();
        let Some(graph) = resident.as_mut() else {
            return Ok(false);
        };
        // A compaction or earlier photo-style lookup can leave only flat
        // IDs. Build once before the repeated lookups, never once per face.
        if graph.delta.is_none() && !graph.delta_ids.is_empty() {
            let delta = create_rw_index(self.dim, graph.delta_ids.len() as usize)?;
            for (i, id) in graph.delta_ids.iter().enumerate() {
                if i.is_multiple_of(128) && cancelled() {
                    return Err(AiError::Cancelled);
                }
                if let Some(vector) = self.flat.get_f32(id) {
                    delta
                        .add(u64::from(id), &vector)
                        .map_err(|e| AiError::VectorIndex(format!("delta grouping: {e}")))?;
                }
            }
            if cancelled() {
                return Err(AiError::Cancelled);
            }
            graph.delta = Some(delta);
        }
        Ok(graph.covers(allowed))
    }

    pub fn graph_loaded(&self) -> bool {
        self.graph.try_read().is_some_and(|slot| slot.is_some())
    }

    pub fn release_graph(&self) {
        if let Some(mut slot) = self.graph.try_write() {
            let expired = slot.take();
            drop(slot);
            drop(expired);
        }
    }

    /// Vector dimensionality.
    pub const fn dim(&self) -> usize {
        self.dim
    }

    /// Reference to the underlying flat `f16` vector store.
    pub fn flat(&self) -> &Arc<FlatVectorStore> {
        &self.flat
    }

    /// Path to the `.usearch` base index file.
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    /// Returns `true` if a read-only mmap base `.usearch` index is currently loaded.
    pub fn has_base(&self) -> bool {
        self.graph.read().as_ref().is_some_and(|g| g.base.is_some())
    }

    /// Number of vectors currently residing in the in-RAM delta index.
    pub fn delta_len(&self) -> usize {
        self.graph
            .read()
            .as_ref()
            .map_or(0, |g| g.delta_ids.len() as usize)
    }

    /// Number of active tombstoned vector IDs.
    pub fn tombstone_len(&self) -> u64 {
        self.tombstones.read().len()
    }

    // This small side file belongs to the derived base, not to backups.
    // An index rebuilt from the canonical flat rows needs no overrides.
    fn replaced_path(&self) -> PathBuf {
        self.base_path.with_extension("replaced.roar")
    }

    /// L2-normalizes `vec_f32`, updates the flat store and any resident delta.
    pub fn add(&self, vector_id: u32, vec_f32: &[f32]) -> Result<(), AiError> {
        if vec_f32.len() != self.dim {
            return Err(AiError::InvalidInput(format!(
                "vector dim mismatch: expected {}, got {}",
                self.dim,
                vec_f32.len()
            )));
        }
        let norm = l2_normalize(vec_f32);
        let mut graph = self.graph.write();
        if u64::from(vector_id) < self.flat.count() {
            // Normal imports append. A replay or in-place repair can reuse
            // a key still in the saved graph. Shadow it before the write so
            // even a cold reopen uses the canonical row, never the old one.
            self.rewrite_epoch.fetch_add(1, Ordering::Relaxed);
            let in_base = graph.as_ref().map_or_else(
                || self.base_path.is_file(),
                |g| {
                    g.base
                        .as_ref()
                        .is_some_and(|b| b.contains(u64::from(vector_id)))
                },
            );
            if in_base {
                let path = self.replaced_path();
                let mut replaced = load_id_set(&path)?;
                if replaced.insert(vector_id) {
                    persist_id_set(&path, &replaced)?;
                }
            }
        }
        self.flat.write_vector(vector_id, &norm)?;
        if let Some(graph) = graph.as_mut() {
            graph.insert(vector_id, &norm)?;
        }

        let mut tombstones = self.tombstones.write();
        if tombstones.remove(vector_id) {
            if let Err(err) = persist_id_set(&self.tombstone_path, &tombstones) {
                // Journal replay must retry the bitmap write before acknowledging the add.
                tombstones.insert(vector_id);
                return Err(err);
            }
        }

        Ok(())
    }

    /// Marks `vector_id` deleted in the persistent `.tombstones.roar` bitmap.
    pub fn mark_deleted(&self, vector_id: u32) -> Result<(), AiError> {
        self.mark_deleted_many([vector_id])
    }

    /// Marks every id in `vector_ids` deleted, writing the tombstone file once.
    pub fn mark_deleted_many(
        &self,
        vector_ids: impl IntoIterator<Item = u32>,
    ) -> Result<(), AiError> {
        let ids: Vec<u32> = vector_ids.into_iter().collect();
        if ids.is_empty() {
            return Ok(());
        }
        let mut graph = self.graph.write();
        {
            let mut tombstones = self.tombstones.write();
            let mut inserted = Vec::new();
            for &id in &ids {
                if tombstones.insert(id) {
                    inserted.push(id);
                }
            }
            if !inserted.is_empty() {
                if let Err(err) = persist_id_set(&self.tombstone_path, &tombstones) {
                    // No commit. The next journal drain must try the disk again,
                    // including when the original batch repeated an ID.
                    for id in inserted {
                        tombstones.remove(id);
                    }
                    return Err(err);
                }
            }
        }
        if let Some(graph) = graph.as_mut() {
            for id in ids {
                if graph.delta_ids.remove(id) {
                    if let Some(delta) = &graph.delta {
                        let _ = delta.remove(u64::from(id));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn sync_data(&self) -> Result<(), AiError> {
        self.flat.sync_data()
    }

    /// Amortize rebuilds as a library grows. Rebuilding a million-item
    /// base after each 20k additions makes long imports increasingly slow.
    pub fn needs_compaction(&self) -> bool {
        let threshold = (self.flat.count() / 10).clamp(DELTA_COMPACT_THRESHOLD as u64, 100_000);
        let Some(resident) = self.graph.try_read() else {
            return false;
        };
        let missing = match resident.as_ref() {
            Some(g) => {
                if g.delta_ids.len() >= threshold {
                    return true;
                }
                g.base.is_none()
            }
            None => !self.base_path.is_file(),
        };
        missing && self.flat.count().saturating_sub(self.tombstone_len()) >= threshold
    }

    pub fn has_embedding(&self, id: u32) -> bool {
        !self.tombstones.read().contains(id) && self.flat.has_embedding(id)
    }

    /// Returns the total number of slots allocated in the append-only `.f16` store,
    /// used as a monotonic floor so deleted `vector_id` slots are never reused.
    pub fn flat_count(&self) -> u64 {
        self.flat.count()
    }

    /// Rebuilds the base `.usearch` index from all non-tombstoned rows in `vectors.f16`,
    /// atomically swaps it onto disk, re-opens via read-only `Index::view`, and clears delta.
    pub fn compact_and_swap(&self) -> Result<(), AiError> {
        self.rebuild_from_flat()
    }

    /// Reconstructs `.usearch` from `vectors.f16` (excluding tombstones) and opens it read-only via `view()`.
    pub fn rebuild_from_flat(&self) -> Result<(), AiError> {
        self.rebuild_until(|| false)
    }

    /// Cancellation discards only the uncommitted graph. A current base
    /// and incoming vectors stay searchable while reconstruction is running.
    pub fn rebuild_until(&self, cancelled: impl Fn() -> bool + Sync) -> Result<(), AiError> {
        self.load_graph_until(false, &cancelled)?;
        let (count, rewrite_epoch, tombstones_snapshot) = {
            let _guard = self.graph.read();
            (
                self.flat.count(),
                self.rewrite_epoch.load(Ordering::Relaxed),
                self.tombstones.read().clone(),
            )
        };

        let mut active_ids = Vec::new();
        for id_u64 in 0..count {
            let id = id_u64 as u32;
            if id.is_multiple_of(256) && cancelled() {
                return Err(AiError::Cancelled);
            }
            if !tombstones_snapshot.contains(id) && self.flat.has_embedding(id) {
                active_ids.push(id);
            }
        }

        let rebuilt = create_rw_index(self.dim, active_ids.len().max(1))?;
        if active_ids.len() <= 10_000 {
            for &id in &active_ids {
                if cancelled() {
                    return Err(AiError::Cancelled);
                }
                if let Some(vec_f32) = self.flat.get_f32(id) {
                    rebuilt
                        .add(id as u64, &vec_f32)
                        .map_err(|e| AiError::VectorIndex(format!("rebuild add {id}: {e}")))?;
                }
            }
        } else {
            // Return the pool to other work (e.g. manual People reviews) between
            // batches. Per-vector cancellation also remains active inside each batch.
            for batch in active_ids.chunks(128) {
                crate::bounded_compute(|| {
                    batch.par_iter().try_for_each(|&id| -> Result<(), AiError> {
                        if cancelled() {
                            return Err(AiError::Cancelled);
                        }
                        if let Some(vec_f32) = self.flat.get_f32(id) {
                            rebuilt.add(id as u64, &vec_f32).map_err(|e| {
                                AiError::VectorIndex(format!("rebuild add {id}: {e}"))
                            })?;
                        }
                        Ok(())
                    })
                })?;
            }
        }

        if cancelled() {
            return Err(AiError::Cancelled);
        }
        let unique_suffix = uuid::Uuid::new_v4().simple().to_string();
        let tmp_path = PathBuf::from(format!(
            "{}.{}.tmp",
            self.base_path.display(),
            &unique_suffix[..8]
        ));
        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| AiError::InvalidInput("non-UTF8 base index tmp path".to_string()))?;
        let persist = || -> Result<(), AiError> {
            rebuilt
                .save(tmp_str)
                .map_err(|e| AiError::VectorIndex(format!("save tmp base index: {e}")))?;
            // Flush before the swap. Windows needs write access to flush a file.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&tmp_path)?
                .sync_all()?;
            if cancelled() {
                return Err(AiError::Cancelled);
            }
            Ok(())
        };
        persist().inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })?;
        drop(rebuilt);

        // Preserve new rows without copying their vectors or creating a
        // second graph. The flat store already contains the appended rows.
        let mut slot = self.graph.write();
        let Some(current) = slot.as_mut() else {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AiError::Cancelled);
        };
        let mut next = Graph {
            base: None,
            delta: None,
            delta_ids: current
                .delta_ids
                .iter()
                .filter(|&id| u64::from(id) >= count)
                .collect(),
        };
        if cancelled() || self.rewrite_epoch.load(Ordering::Relaxed) != rewrite_epoch {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AiError::Cancelled);
        }
        current.base = None;
        if let Err(e) =
            truongphoto_core::process::rename_with_windows_retry(&tmp_path, &self.base_path)
        {
            let _ = std::fs::remove_file(&tmp_path);
            current.base = open_base_view(&self.base_path, self.dim).ok();
            return Err(e.into());
        }
        // A crash before cleanup only causes redundant exact scoring.
        let _ = std::fs::remove_file(self.replaced_path());
        next.base = Some(open_base_view(&self.base_path, self.dim)?);
        *current = next;
        Ok(())
    }

    // Face grouping repeats this operation for each face with the same set
    // of live IDs. Avoid copying that bitmap on every neighbour lookup.
    fn live_ids<'a>(&self, allowed: &'a RoaringBitmap) -> Cow<'a, RoaringBitmap> {
        let removed = self.tombstones.read();
        if removed.is_empty() || removed.is_disjoint(allowed) {
            Cow::Borrowed(allowed)
        } else {
            Cow::Owned(allowed - &*removed)
        }
    }

    /// Exact parallel SIMD cosine scan over `allowed - tombstones`.
    pub fn search_exact(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Vec<(u32, f32)> {
        if k == 0 || query.len() != self.dim || allowed.is_empty() {
            return Vec::new();
        }
        let effective = self.live_ids(allowed);
        self.flat.exact_top_k(query, &effective, k)
    }

    /// Filtered search over the saved base and current rows, excluding deleted vectors.
    pub fn search_hnsw(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Result<Vec<(u32, f32)>, AiError> {
        if k == 0 || query.len() != self.dim || allowed.is_empty() {
            return Ok(Vec::new());
        }
        let effective = self.live_ids(allowed);
        if effective.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(hits) = self.graph_candidates(query, &effective, k, &|| false)? {
            return Ok(hits);
        }
        Ok(self.flat.exact_top_k(query, &effective, k))
    }

    // A concurrent unload can remove the accelerator between planning and
    // scoring. Report that to the caller so its flat fallback stays cancellable.
    fn graph_candidates(
        &self,
        query: &[f32],
        effective: &RoaringBitmap,
        wanted: usize,
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<Option<RankedHits>, AiError> {
        let resident = self.graph.read();
        let Some(graph) = resident.as_ref().filter(|g| g.covers(effective)) else {
            return Ok(None);
        };
        if cancelled() {
            return Err(AiError::Cancelled);
        }
        let norm_query = l2_normalize(query);
        let wanted = wanted.min(effective.len() as usize);
        let base_count = graph.base.as_ref().map_or(0, |b| wanted.min(b.size()));
        let delta_count = wanted.min(graph.delta_ids.len() as usize);
        // The base filter skips every ID in the delta, so no per-query
        // deduplication table is needed for either delta representation.
        let mut hits = Vec::with_capacity(
            base_count
                + if graph.delta.is_some() {
                    delta_count
                } else {
                    0
                },
        );
        if let Some(base) = graph.base.as_ref().filter(|_| base_count > 0) {
            let matches = base
                .filtered_search(&norm_query, base_count, |key| {
                    let id = key as u32;
                    effective.contains(id) && !graph.delta_ids.contains(id)
                })
                .map_err(|e| AiError::VectorIndex(format!("base filtered_search: {e}")))?;
            hits.extend(
                matches
                    .keys
                    .into_iter()
                    .zip(matches.distances)
                    .map(|(key, dist)| (key as u32, 1.0 - dist)),
            );
        }
        if delta_count > 0 {
            if cancelled() {
                return Err(AiError::Cancelled);
            }
            if let Some(delta) = &graph.delta {
                let matches = delta
                    .filtered_search(&norm_query, delta_count, |key| {
                        effective.contains(key as u32)
                    })
                    .map_err(|e| AiError::VectorIndex(format!("delta filtered_search: {e}")))?;
                hits.extend(
                    matches
                        .keys
                        .into_iter()
                        .zip(matches.distances)
                        .map(|(key, dist)| (key as u32, 1.0 - dist)),
                );
            } else {
                // USearch cosine distances and flat f16 dot products can
                // differ even for identical vectors. Score the short list
                // and recent imports together so ties always use the ID.
                let mut ids = &graph.delta_ids & effective;
                drop(resident);
                ids.extend(hits.into_iter().map(|(id, _)| id));
                return self
                    .flat
                    .exact_top_k_until(query, &ids, wanted, cancelled)
                    .map(Some);
            }
        }
        drop(resident);
        if cancelled() {
            return Err(AiError::Cancelled);
        }
        top_k_sort(&mut hits, wanted);
        Ok(Some(hits))
    }

    /// Hybrid query planner:
    /// - Uses `ExactSimd` when `(allowed - tombstones).len() <= EXACT_SCAN_THRESHOLD`
    /// - Uses `Hnsw` over Base + Delta when cardinality exceeds `EXACT_SCAN_THRESHOLD`
    pub fn search_hybrid(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Result<(Vec<(u32, f32)>, PlannerMode), AiError> {
        self.search_hybrid_until(query, allowed, k, || false)
    }

    pub fn search_hybrid_until(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<(Vec<(u32, f32)>, PlannerMode), AiError> {
        if cancelled() {
            return Err(AiError::Cancelled);
        }
        if k == 0 || query.len() != self.dim || allowed.is_empty() {
            return Ok((Vec::new(), PlannerMode::ExactSimd));
        }
        let effective = self.live_ids(allowed);
        // Small or highly filtered queries never need to open the graph.
        if effective.len() > EXACT_SCAN_THRESHOLD {
            self.prepare_updates(&cancelled)?;
            if let Some(hits) = self.graph_candidates(query, &effective, k, &cancelled)? {
                return Ok((hits, PlannerMode::Hnsw));
            }
        }
        let hits = self
            .flat
            .exact_top_k_until(query, &effective, k, &cancelled)?;
        Ok((hits, PlannerMode::ExactSimd))
    }
}

impl HybridVectorIndex {
    /// Nearest neighbours among `allowed` through HNSW whenever it covers every vector, however
    /// few ids are allowed (approximate, but no full scan per query); otherwise an exact scan.
    /// For many queries over the same large set, such as building a neighbour graph.
    pub fn search_approx(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Result<Vec<(u32, f32)>, AiError> {
        self.search_hnsw(query, allowed, k)
    }
}

pub(crate) fn create_rw_index(dim: usize, capacity: usize) -> Result<Index, AiError> {
    // Spend more time choosing neighbours during large photo rebuilds.
    // This improves filtered recall without a larger resident graph or
    // extra work on each query. Face grouping retains its cheaper build.
    let large_photos =
        dim >= truongphoto_core::AiTier::Tier1.dim() && capacity as u64 > EXACT_SCAN_THRESHOLD;
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        connectivity: 16,
        expansion_add: if large_photos { 384 } else { 128 },
        expansion_search: HNSW_EF_SEARCH,
        multi: false,
    };
    let index = Index::new(&options)
        .map_err(|e| AiError::VectorIndex(format!("usearch Index::new: {e}")))?;
    index
        .reserve(capacity.max(1))
        .map_err(|e| AiError::VectorIndex(format!("usearch reserve: {e}")))?;
    Ok(index)
}

fn open_base_view(path: &Path, dim: usize) -> Result<Index, AiError> {
    let path_str = path
        .to_str()
        .ok_or_else(|| AiError::InvalidInput("non-UTF8 base index path".to_string()))?;
    let meta = Index::metadata(path_str)
        .map_err(|e| AiError::VectorIndex(format!("usearch metadata {}: {e}", path.display())))?;
    let index = Index::new(&meta.into())
        .map_err(|e| AiError::VectorIndex(format!("usearch Index::new(meta): {e}")))?;
    index
        .view(path_str)
        .map_err(|e| AiError::VectorIndex(format!("usearch view {}: {e}", path.display())))?;
    if index.dimensions() != dim {
        return Err(AiError::VectorIndex(format!(
            "dimension mismatch for {}: expected {dim}, found {}",
            path.display(),
            index.dimensions()
        )));
    }
    index.change_expansion_search(HNSW_EF_SEARCH);
    Ok(index)
}

fn load_id_set(path: &Path) -> Result<RoaringBitmap, AiError> {
    if !path.try_exists()? {
        return Ok(RoaringBitmap::new());
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    RoaringBitmap::deserialize_from(reader).map_err(|e| {
        AiError::VectorIndex(format!("deserialize vector IDs {}: {e}", path.display()))
    })
}

fn persist_id_set(path: &Path, ids: &RoaringBitmap) -> Result<(), AiError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
    {
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::new(file);
        ids.serialize_into(&mut writer).map_err(|e| {
            AiError::VectorIndex(format!("serialize vector IDs {}: {e}", path.display()))
        })?;
        use std::io::Write;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    if let Err(e) = truongphoto_core::process::rename_with_windows_retry(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod deferred_tests {
    use super::*;

    #[test]
    fn deferred_grouping_recovers_only_live_vectors_and_can_release_again() {
        let dir = tempfile::tempdir().unwrap();
        let query = [1., 0., 0., 0.];
        let ids = RoaringBitmap::from_iter([0, 3, 9]);
        {
            let first = HybridVectorIndex::open(dir.path(), "deferred", 4).unwrap();
            first.add(0, &query).unwrap();
            first.add(1, &[0., 1., 0., 0.]).unwrap();
            first.compact_and_swap().unwrap();
            first.add(3, &[0.2, 0., 1., 0.]).unwrap();
        }
        let index = HybridVectorIndex::open_deferred(dir.path(), "deferred", 4).unwrap();
        assert!(!index.graph_loaded());
        assert!(index.has_embedding(0));
        index.mark_deleted(1).unwrap();
        index.add(9, &[0.4, 0., 0., 1.]).unwrap();
        assert_eq!(index.search_hnsw(&query, &ids, 3).unwrap().len(), 3);
        assert!(!index.graph_loaded());
        let calls = std::cell::Cell::new(0);
        let outcome = index.prepare_grouping(&ids, || {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        });
        assert!(matches!(outcome, Err(AiError::Cancelled)));
        assert!(!index.graph_loaded());
        assert!(index.prepare_grouping(&ids, || false).unwrap());
        assert!(index.has_base());
        assert_eq!(index.delta_len(), 2);
        assert_eq!(index.search_hnsw(&query, &ids, 3).unwrap().len(), 3);
        index.release_graph();
        assert_eq!(index.delta_len(), 0);
        assert!(!index.graph_loaded());
        assert!(index.has_embedding(9));
        assert!(!index.has_embedding(1));
        assert!(index.prepare_grouping(&ids, || false).unwrap());
        assert_eq!(index.search_hnsw(&query, &ids, 3).unwrap()[0].0, 0);
    }

    #[test]
    fn cleanup_and_narrow_search_leave_a_saved_graph_cold() {
        let dir = tempfile::tempdir().unwrap();
        let q = [1., 0., 0., 0.];
        {
            let first = HybridVectorIndex::open(dir.path(), "photos", 4).unwrap();
            first.add(0, &q).unwrap();
            first.add(1, &[0., 1., 0., 0.]).unwrap();
            first.compact_and_swap().unwrap();
        }
        let idx = HybridVectorIndex::open_deferred(dir.path(), "photos", 4).unwrap();
        idx.mark_deleted(0).unwrap();
        idx.add(2, &q).unwrap();
        let ids = RoaringBitmap::from_iter([0, 1, 2]);
        let (hits, mode) = idx.search_hybrid(&q, &ids, 2).unwrap();
        assert_eq!(mode, PlannerMode::ExactSimd);
        assert_eq!(hits.iter().map(|p| p.0).collect::<Vec<_>>(), vec![2, 1]);
        assert!(!idx.graph_loaded());
        let mut large = RoaringBitmap::new();
        large.insert_range(0..40_000);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stopped = idx.search_hybrid_until(&q, &large, 2, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0
        });
        assert!(matches!(stopped, Err(AiError::Cancelled)));
        assert!(!idx.graph_loaded());
        let (hits, mode) = idx.search_hybrid(&q, &large, 2).unwrap();
        assert_eq!(mode, PlannerMode::Hnsw);
        assert_eq!(hits[0].0, 2);
        assert_eq!(idx.delta_len(), 1);
    }

    #[test]
    fn cold_photo_search_scans_recent_vectors_until_repeated_grouping_needs_them() {
        let dir = tempfile::tempdir().unwrap();
        let q = [1., 0., 0., 0.];
        {
            let idx = HybridVectorIndex::open(dir.path(), "mixed", 4).unwrap();
            idx.add(0, &[0., 1., 0., 0.]).unwrap();
            idx.add(1, &[0.8, 0.6, 0., 0.]).unwrap();
            idx.compact_and_swap().unwrap();
            idx.add(3, &q).unwrap();
            idx.add(4, &q).unwrap();
            idx.mark_deleted(4).unwrap();
            idx.sync_data().unwrap();
        }
        let idx = HybridVectorIndex::open_deferred(dir.path(), "mixed", 4).unwrap();
        let mut ids = RoaringBitmap::new();
        ids.insert_range(0..40_000);
        let indexed = || idx.graph.read().as_ref().is_some_and(|g| g.delta.is_some());
        let (hits, mode) = idx.search_hybrid(&q, &ids, 2).unwrap();
        assert_eq!(mode, PlannerMode::Hnsw);
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(idx.delta_len(), 1); // Skip both the gap and the tombstone.
        assert!(!indexed());
        idx.add(5, &q).unwrap();
        idx.mark_deleted(3).unwrap();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 5);
        assert!(!indexed());
        assert!(matches!(
            idx.prepare_grouping(&ids, || true),
            Err(AiError::Cancelled)
        ));
        assert!(!indexed());
        assert!(idx.prepare_grouping(&ids, || false).unwrap());
        assert!(indexed());
        assert_eq!(idx.search_approx(&q, &ids, 1).unwrap()[0].0, 5);
        idx.release_graph();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 5);
        assert!(!indexed());
    }

    #[test]
    fn broad_search_preserves_scope_and_keeps_only_current_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let idx = HybridVectorIndex::open(dir.path(), "photos", 4).unwrap();
        let query = [1., 0., 0., 0.];
        for id in [0, 1, 2, 4] {
            idx.add(id, &query).unwrap();
        }
        idx.add(3, &[0.8, 0.6, 0., 0.]).unwrap();
        idx.compact_and_swap().unwrap();
        idx.add(0, &[0., 1., 0., 0.]).unwrap(); // Supersedes a perfect match.
        idx.add(5, &query).unwrap();
        idx.add(6, &query).unwrap();
        idx.mark_deleted(1).unwrap();

        let mut ids = RoaringBitmap::new();
        ids.insert_range(0..40_000);
        ids.remove(2);
        ids.remove(6);
        let (hits, mode) = idx.search_hybrid(&query, &ids, 10).unwrap();
        assert_eq!(mode, PlannerMode::Hnsw);
        assert_eq!(hits.iter().map(|p| p.0).collect::<Vec<_>>(), [4, 5, 3, 0]);
        assert_eq!(idx.search_hybrid(&query, &ids, 2).unwrap().0, hits[..2]);
        assert_eq!(idx.search_approx(&query, &ids, 10).unwrap().len(), 4);
        ids.remove(1);
        assert!(matches!(idx.live_ids(&ids), Cow::Borrowed(_)));
        assert_eq!(idx.search_hybrid(&query, &ids, 10).unwrap().0, hits);
    }

    #[test]
    fn replacement_survives_idle_release_restart_and_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let q = [1., 0., 0., 0.];
        let other = [0., 1., 0., 0.];
        let mut ids = RoaringBitmap::new();
        ids.insert_range(0..40_000);
        let idx = HybridVectorIndex::open(dir.path(), "repairs", 4).unwrap();
        idx.add(0, &q).unwrap();
        idx.add(1, &other).unwrap();
        idx.add(2, &[0.8, 0.6, 0., 0.]).unwrap();
        idx.rebuild_from_flat().unwrap();
        idx.add(0, &other).unwrap();
        idx.release_graph();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 2);
        idx.release_graph();
        idx.add(1, &q).unwrap();
        assert!(!idx.graph_loaded());
        idx.sync_data().unwrap();
        drop(idx);
        let idx = HybridVectorIndex::open(dir.path(), "repairs", 4).unwrap();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 1);

        // Simulate a write after the snapshot, while building off-lock.
        let injected = std::sync::atomic::AtomicBool::new(false);
        let result = idx.rebuild_until(|| {
            if !injected.swap(true, Ordering::Relaxed) {
                idx.add(1, &other).unwrap();
            }
            false
        });
        assert!(matches!(result, Err(AiError::Cancelled)));
        assert!(idx.replaced_path().is_file());
        idx.release_graph();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 2);
        idx.rebuild_from_flat().unwrap();
        assert!(!idx.replaced_path().exists());
        idx.release_graph();
        assert_eq!(idx.search_hybrid(&q, &ids, 1).unwrap().0[0].0, 2);
    }

    #[test]
    fn exact_search_merges_bounded_blocks_and_cancels_without_partial_results() {
        let dir = tempfile::tempdir().unwrap();
        let index = HybridVectorIndex::open_deferred(dir.path(), "photos", 4).unwrap();
        index.add(0, &[0., 1., 0., 0.]).unwrap();
        index.add(32_768, &[1., 0., 0., 0.]).unwrap();
        index.add(32_769, &[1., 0., 0., 0.]).unwrap();
        let mut ids = RoaringBitmap::new();
        ids.insert_range(0..32_770);
        let q = [1., 0., 0., 0.];
        let (hits, _) = index.search_hybrid(&q, &ids, 2).unwrap();
        assert_eq!(hits, vec![(32768, 1.), (32769, 1.)]);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stopped = index.search_hybrid_until(&q, &ids, 2, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 3
        });
        assert!(matches!(stopped, Err(AiError::Cancelled)));
    }

    #[test]
    fn gaps_outside_the_grouping_set_do_not_require_an_exhaustive_search() {
        let dir = tempfile::tempdir().unwrap();
        let index = HybridVectorIndex::open_deferred(dir.path(), "small", 4).unwrap();
        index.add(5, &[1., 0., 0., 0.]).unwrap();
        index.add(15, &[0., 1., 0., 0.]).unwrap();
        let ids = RoaringBitmap::from_iter([5, 15]);
        assert!(index.prepare_grouping(&ids, || false).unwrap());
        assert_eq!(index.delta_len(), 2);
        index.release_graph();
        assert!(!index.graph_loaded());
        assert_eq!(index.search_exact(&[1., 0., 0., 0.], &ids, 2).len(), 2);
    }
}
