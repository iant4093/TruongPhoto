use crate::vector::flat_store::{l2_normalize, top_k_sort, FlatReader, FlatVectorStore};
use crate::AiError;
use parking_lot::RwLock;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use truongphoto_core::PlannerMode;
use usearch::ffi::{IndexOptions, MetricKind, ScalarKind};
use usearch::Index;

/// Cardinality threshold below which exact parallel SIMD scan runs instead of HNSW.
pub const EXACT_SCAN_THRESHOLD: u64 = 35_000;

/// Delta index size threshold recommending compaction into the mmap-backed base `.usearch` file.
pub const DELTA_COMPACT_THRESHOLD: usize = 20_000;

/// HNSW `efSearch` parameter for high-recall filtered queries.
pub const HNSW_EF_SEARCH: usize = 256;

/// Hybrid vector index combining:
/// - `FlatVectorStore` (`<name>.f16`): canonical mmap-backed `f16` vectors for exact SIMD scan & full recovery
/// - `base` (`<name>.usearch`): read-only `Index::view` mmap HNSW graph
/// - `delta`: mutable in-RAM USearch HNSW graph for recent inserts/updates
/// - `tombstones` (`<name>.tombstones.roar`): persistent `RoaringBitmap` of deleted vector IDs
pub struct HybridVectorIndex {
    dim: usize,
    base_path: PathBuf,
    tombstone_path: PathBuf,
    flat: Arc<FlatVectorStore>,
    base: RwLock<Option<Index>>,
    delta: RwLock<Index>,
    delta_ids: RwLock<RoaringBitmap>,
    tombstones: RwLock<RoaringBitmap>,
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
        let tombstones = load_tombstones(&dir.join(format!("{name}.tombstones.roar")))?;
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
        std::fs::create_dir_all(dir)?;
        let flat_path = dir.join(format!("{name}.f16"));
        let base_path = dir.join(format!("{name}.usearch"));
        let tombstone_path = dir.join(format!("{name}.tombstones.roar"));

        let flat = Arc::new(FlatVectorStore::open(&flat_path, dim)?);
        // The tombstone list and HNSW base are derived data. If either was damaged (for example
        // by a power cut mid-write), carry on without it rather than fail to start: search falls
        // back to the exact scan, and which photos may be returned always comes from the database.
        let tombstones = load_tombstones(&tombstone_path).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "vector tombstones unreadable; starting with none");
            RoaringBitmap::new()
        });
        let base = if flat.count() > 0 && base_path.is_file() {
            match open_base_view(&base_path) {
                Ok(view) => Some(view),
                Err(err) => {
                    tracing::warn!(error = %err, path = %base_path.display(),
                        "vector base index unreadable; it will be rebuilt");
                    let _ = std::fs::remove_file(&base_path);
                    None
                }
            }
        } else {
            None
        };
        let delta = create_rw_index(dim, 1024)?;
        let mut delta_ids = RoaringBitmap::new();

        // Replay any uncompacted non-tombstoned vectors present in `vectors.f16` that are not yet
        // covered by the persisted `.usearch` base index so newly indexed assets survive restart
        // even in large (>35k) libraries using the HNSW query path.
        if let Some(ref base_idx) = base {
            let flat_count = flat.count();
            for id_u64 in 0..flat_count {
                let id = id_u64 as u32;
                if tombstones.contains(id) || base_idx.contains(id_u64) {
                    continue;
                }
                if let Some(vec_f32) = flat.get_f32(id) {
                    if delta.size() >= delta.capacity() {
                        let next_cap = (delta.capacity().saturating_mul(2)).max(1024);
                        delta
                            .reserve(next_cap)
                            .map_err(|e| AiError::VectorIndex(format!("delta reserve: {e}")))?;
                    }
                    delta
                        .add(id_u64, &vec_f32)
                        .map_err(|e| AiError::VectorIndex(format!("delta replay add: {e}")))?;
                    delta_ids.insert(id);
                }
            }
        }

        Ok(Self {
            dim,
            base_path,
            tombstone_path,
            flat,
            base: RwLock::new(base),
            delta: RwLock::new(delta),
            delta_ids: RwLock::new(delta_ids),
            tombstones: RwLock::new(tombstones),
        })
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
        self.base.read().is_some()
    }

    /// Number of vectors currently residing in the in-RAM delta index.
    pub fn delta_len(&self) -> usize {
        self.delta_ids.read().len() as usize
    }

    /// Number of active tombstoned vector IDs.
    pub fn tombstone_len(&self) -> u64 {
        self.tombstones.read().len()
    }

    /// L2-normalizes `vec_f32`, writes to `vectors.f16`, and inserts into the in-RAM delta index.
    pub fn add(&self, vector_id: u32, vec_f32: &[f32]) -> Result<(), AiError> {
        if vec_f32.len() != self.dim {
            return Err(AiError::InvalidInput(format!(
                "vector dim mismatch: expected {}, got {}",
                self.dim,
                vec_f32.len()
            )));
        }
        let norm = l2_normalize(vec_f32);
        self.flat.write_vector(vector_id, &norm)?;

        {
            let delta = self.delta.write();
            let mut delta_ids = self.delta_ids.write();
            if delta_ids.contains(vector_id) {
                let _ = delta.remove(vector_id as u64);
            }
            if delta.size() >= delta.capacity() {
                let next_cap = (delta.capacity().saturating_mul(2)).max(1024);
                delta
                    .reserve(next_cap)
                    .map_err(|e| AiError::VectorIndex(format!("delta reserve: {e}")))?;
            }
            delta
                .add(vector_id as u64, &norm)
                .map_err(|e| AiError::VectorIndex(format!("delta add: {e}")))?;
            delta_ids.insert(vector_id);
        }

        let mut tombstones = self.tombstones.write();
        if tombstones.remove(vector_id) {
            if let Err(err) = persist_tombstones(&self.tombstone_path, &tombstones) {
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
        {
            let mut tombstones = self.tombstones.write();
            let mut inserted = Vec::new();
            for &id in &ids {
                if tombstones.insert(id) {
                    inserted.push(id);
                }
            }
            if !inserted.is_empty() {
                if let Err(err) = persist_tombstones(&self.tombstone_path, &tombstones) {
                    // No commit. The next journal drain must try the disk again,
                    // including when the original batch repeated an ID.
                    for id in inserted {
                        tombstones.remove(id);
                    }
                    return Err(err);
                }
            }
        }
        // Acquire `delta` before `delta_ids` (matching `add` and `rebuild_from_flat`) to prevent AB-BA deadlocks.
        {
            let delta = self.delta.write();
            let mut delta_ids = self.delta_ids.write();
            for id in ids {
                if delta_ids.remove(id) {
                    let _ = delta.remove(id as u64);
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
        self.delta_len() as u64 >= threshold
            || (!self.has_base()
                && self.flat.count().saturating_sub(self.tombstone_len()) >= threshold)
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
        let count = self.flat.count();
        let tombstones_snapshot = self.tombstones.read().clone();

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
            crate::bounded_compute(|| {
                active_ids
                    .par_iter()
                    .try_for_each(|&id| -> Result<(), AiError> {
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
        let persist = || -> Result<Index, AiError> {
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
            create_rw_index(self.dim, 1024)
        };
        let new_delta = persist().inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })?;
        drop(rebuilt);

        // Publish the base and delta as a pair. Searches take the same
        // base -> delta -> delta_ids lock order and never see a half-swap.
        let mut base_guard = self.base.write();
        *base_guard = None;
        if let Err(e) =
            truongphoto_core::process::rename_with_windows_retry(&tmp_path, &self.base_path)
        {
            let _ = std::fs::remove_file(&tmp_path);
            *base_guard = open_base_view(&self.base_path).ok();
            return Err(e.into());
        }
        *base_guard = Some(open_base_view(&self.base_path)?);

        // Preserve any vectors added concurrently while the base index was rebuilding (id >= count).
        let mut delta_guard = self.delta.write();
        let mut delta_ids_guard = self.delta_ids.write();
        let mut surviving_ids = RoaringBitmap::new();
        for id in delta_ids_guard.iter() {
            if u64::from(id) >= count {
                if let Some(vec_f32) = self.flat.get_f32(id) {
                    if new_delta.size() + 1 >= new_delta.capacity() {
                        new_delta
                            .reserve(new_delta.capacity().max(1024) * 2)
                            .map_err(|e| AiError::VectorIndex(format!("delta reserve: {e}")))?;
                    }
                    new_delta
                        .add(u64::from(id), &vec_f32)
                        .map_err(|e| AiError::VectorIndex(format!("delta add {id}: {e}")))?;
                    surviving_ids.insert(id);
                }
            }
        }
        *delta_guard = new_delta;
        *delta_ids_guard = surviving_ids;

        Ok(())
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
        let effective = {
            let tombstones = self.tombstones.read();
            allowed - &*tombstones
        };
        self.flat.exact_top_k(query, &effective, k)
    }

    /// HNSW filtered search over Base (read-only mmap view) + Delta (in-RAM RW), excluding tombstones.
    pub fn search_hnsw(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Result<Vec<(u32, f32)>, AiError> {
        if k == 0 || query.len() != self.dim || allowed.is_empty() {
            return Ok(Vec::new());
        }
        let norm_query = l2_normalize(query);
        let tombstones = self.tombstones.read();
        let effective = allowed - &*tombstones;
        drop(tombstones);
        if effective.is_empty() {
            return Ok(Vec::new());
        }

        let base_guard = self.base.read();
        let delta_guard = self.delta.read();
        let delta_ids = self.delta_ids.read();
        let cap = k.min(effective.len() as usize).saturating_mul(2);
        let mut merged: HashMap<u32, f32> = HashMap::with_capacity(cap);

        {
            if let Some(base) = base_guard.as_ref() {
                if base.size() > 0 {
                    let matches = base
                        .filtered_search(&norm_query, k, |key| {
                            let id = key as u32;
                            effective.contains(id) && !delta_ids.contains(id)
                        })
                        .map_err(|e| AiError::VectorIndex(format!("base filtered_search: {e}")))?;
                    for (key, dist) in matches.keys.into_iter().zip(matches.distances) {
                        let sim = 1.0 - dist;
                        merged.insert(key as u32, sim);
                    }
                }
            }
        }

        {
            if delta_guard.size() > 0 {
                let matches = delta_guard
                    .filtered_search(&norm_query, k, |key| effective.contains(key as u32))
                    .map_err(|e| AiError::VectorIndex(format!("delta filtered_search: {e}")))?;
                for (key, dist) in matches.keys.into_iter().zip(matches.distances) {
                    let sim = 1.0 - dist;
                    merged.insert(key as u32, sim);
                }
            }
        }

        drop(delta_ids);
        drop(delta_guard);
        drop(base_guard);
        let mut results: Vec<(u32, f32)> = merged.into_iter().collect();
        top_k_sort(&mut results, k);
        Ok(results)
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
        if k == 0 || query.len() != self.dim || allowed.is_empty() {
            return Ok((Vec::new(), PlannerMode::ExactSimd));
        }
        let effective = {
            let tombstones = self.tombstones.read();
            allowed - &*tombstones
        };
        if effective.is_empty() {
            return Ok((Vec::new(), PlannerMode::ExactSimd));
        }

        if effective.len() <= EXACT_SCAN_THRESHOLD || !self.hnsw_ready() {
            let hits = self.flat.exact_top_k(query, &effective, k);
            Ok((hits, PlannerMode::ExactSimd))
        } else {
            let hits = self.search_hnsw(query, allowed, k)?;
            Ok((hits, PlannerMode::Hnsw))
        }
    }
}

impl HybridVectorIndex {
    /// Whether the HNSW graphs (base + delta) cover every stored vector.
    fn hnsw_ready(&self) -> bool {
        self.base.read().as_ref().is_some_and(|b| b.size() > 0)
            || self.delta_len() as u64 >= self.flat.count()
    }

    /// Nearest neighbours among `allowed` through HNSW whenever it covers every vector, however
    /// few ids are allowed (approximate, but no full scan per query); otherwise an exact scan.
    /// For many queries over the same large set, such as building a neighbour graph.
    pub fn search_approx(
        &self,
        query: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Result<Vec<(u32, f32)>, AiError> {
        if self.hnsw_ready() {
            self.search_hnsw(query, allowed, k)
        } else {
            Ok(self.search_exact(query, allowed, k))
        }
    }
}

pub(crate) fn create_rw_index(dim: usize, capacity: usize) -> Result<Index, AiError> {
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        connectivity: 16,
        expansion_add: 128,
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

fn open_base_view(path: &Path) -> Result<Index, AiError> {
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
    index.change_expansion_search(HNSW_EF_SEARCH);
    Ok(index)
}

fn load_tombstones(path: &Path) -> Result<RoaringBitmap, AiError> {
    if !path.is_file() {
        return Ok(RoaringBitmap::new());
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    RoaringBitmap::deserialize_from(reader).map_err(|e| {
        AiError::VectorIndex(format!("deserialize tombstones {}: {e}", path.display()))
    })
}

fn persist_tombstones(path: &Path, tombstones: &RoaringBitmap) -> Result<(), AiError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
    {
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::new(file);
        tombstones.serialize_into(&mut writer).map_err(|e| {
            AiError::VectorIndex(format!("serialize tombstones {}: {e}", path.display()))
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
