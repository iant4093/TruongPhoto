use crate::AiError;
use half::f16;
use half::slice::HalfFloatSliceExt;
use memmap2::Mmap;
use parking_lot::RwLock;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::cmp::Ordering;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A rebuild or a large face comparison can occupy every indexing worker for
/// minutes. A search must not wait for that pool while holding a flat-store
/// read lock. Small candidate sets stay on the caller, as do nested Rayon jobs.
/// Larger searches share at most two workers. If threads are scarce or cannot
/// start, scan serially instead of falling back to the global Rayon pool.
fn search_pool(rows: usize) -> Option<&'static rayon::ThreadPool> {
    use std::sync::OnceLock;
    static SEARCH: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if rows <= 2048 || rayon::current_thread_index().is_some() {
        return None;
    }
    SEARCH
        .get_or_init(|| {
            if std::thread::available_parallelism().map_or(1, |n| n.get()) < 4 {
                return None;
            }
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .thread_name(|i| format!("tp-ai-search-{i}"))
                .start_handler(|_| truongphoto_core::process::make_current_thread_background())
                .build()
                .map_err(|err| tracing::warn!(error=%err,"could not start vector search pool"))
                .ok()
        })
        .as_ref()
}

/// 8-byte magic header for `vectors.f16` (`TPVEC16\0`).
pub const FLAT_MAGIC: [u8; 8] = *b"TPVEC16\0";

/// 32-byte aligned header length.
pub const FLAT_HEADER_BYTES: usize = 32;

/// Pre-allocation chunk size in vectors (reduces remap frequency).
pub const CHUNK_VECTORS: usize = 4096;

/// L2-normalizes a float32 slice into a new `Vec<f32>`.
pub fn l2_normalize(vec: &[f32]) -> Vec<f32> {
    let mut normalized = vec.to_vec();
    normalize_in_place(&mut normalized);
    normalized
}

/// L2-normalize in the original allocation. Invalid or zero inputs yield zeros.
pub fn normalize_in_place(vec: &mut [f32]) {
    let mut norm_sq: f64 = 0.0;
    for &x in vec.iter() {
        let xf = x as f64;
        norm_sq += xf * xf;
    }
    let norm = norm_sq.sqrt();
    if norm <= 1e-12 || !norm.is_finite() {
        vec.fill(0.0);
        return;
    }
    let inv = (1.0 / norm) as f32;
    for x in vec {
        *x *= inv;
    }
}

/// Inner product of matching coordinates. Independent partial sums let the
/// compiler use vector instructions in both face comparisons and flat searches.
#[inline]
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 16;
    let len = a.len().min(b.len());
    let (a, tail_a) = a[..len].as_chunks::<LANES>();
    let (b, tail_b) = b[..len].as_chunks::<LANES>();
    let mut lanes = [0.0f32; LANES];
    for (x, y) in a.iter().zip(b) {
        for i in 0..LANES {
            lanes[i] += x[i] * y[i];
        }
    }
    lanes.iter().sum::<f32>() + tail_a.iter().zip(tail_b).map(|(x, y)| x * y).sum::<f32>()
}

struct FlatMmapInner {
    file: File,
    mmap: Option<Mmap>,
    count: u64,
    allocated_bytes: u64,
}

/// Append/update-capable memory-mapped `f16` flat vector store (`vectors.f16`).
pub struct FlatVectorStore {
    path: PathBuf,
    dim: usize,
    inner: RwLock<FlatMmapInner>,
}

impl std::fmt::Debug for FlatVectorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlatVectorStore")
            .field("path", &self.path)
            .field("dim", &self.dim)
            .field("count", &self.count())
            .finish()
    }
}

impl FlatVectorStore {
    /// Opens or creates a `FlatVectorStore` at `path` for fixed dimension `dim`.
    pub fn open(path: &Path, dim: usize) -> Result<Self, AiError> {
        if dim == 0 {
            return Err(AiError::InvalidInput(
                "vector dimension must be > 0".to_string(),
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let existing_len = file.metadata()?.len();
        let row_bytes = (dim as u64) * 2;
        let chunk_bytes = (CHUNK_VECTORS as u64) * row_bytes;

        let (count, allocated_bytes) = if existing_len == 0 {
            let initial_bytes = (FLAT_HEADER_BYTES as u64) + chunk_bytes;
            file.set_len(initial_bytes)?;
            write_header(&mut file, dim as u32, 0, 0)?;
            file.flush()?;
            (0, initial_bytes)
        } else {
            let file_count = checked_count(path, &mut file, existing_len, dim)?;
            (file_count, existing_len)
        };

        let mmap = unsafe { Mmap::map(&file)? };

        Ok(Self {
            path: path.to_path_buf(),
            dim,
            inner: RwLock::new(FlatMmapInner {
                file,
                mmap: Some(mmap),
                count,
                allocated_bytes,
            }),
        })
    }

    /// Vector dimensionality.
    pub const fn dim(&self) -> usize {
        self.dim
    }

    /// Path to the backing `.f16` file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Logical slot count (`max_written_vector_id + 1`).
    pub fn count(&self) -> u64 {
        self.inner.read().count
    }

    /// L2-normalizes `vec_f32`, converts to IEEE-754 `f16`, and writes at slot `vector_id`.
    pub fn write_vector(&self, vector_id: u32, vec_f32: &[f32]) -> Result<(), AiError> {
        if vec_f32.len() != self.dim {
            return Err(AiError::InvalidInput(format!(
                "vector dim mismatch: expected {}, got {}",
                self.dim,
                vec_f32.len()
            )));
        }

        let norm_f32 = l2_normalize(vec_f32);
        let mut f16_buf = vec![f16::ZERO; self.dim];
        f16_buf.convert_from_f32_slice(&norm_f32);
        let payload_bytes: &[u8] = bytemuck::cast_slice(&f16_buf);

        let slot = vector_id as u64;
        let row_bytes = (self.dim as u64) * 2;
        let offset = (FLAT_HEADER_BYTES as u64) + slot * row_bytes;
        let required_end = offset + row_bytes;

        let mut guard = self.inner.write();
        if required_end > guard.allocated_bytes {
            let needed_slots = slot + 1;
            let chunks = needed_slots.div_ceil(CHUNK_VECTORS as u64);
            let new_len = (FLAT_HEADER_BYTES as u64) + chunks * (CHUNK_VECTORS as u64) * row_bytes;
            // Drop mmap before resizing so Windows and POSIX remaps remain clean.
            guard.mmap = None;
            let growth = guard.file.set_len(new_len);
            if growth.is_ok() {
                guard.allocated_bytes = new_len;
            }
            // Even a failed extension (e.g. a full disk) must restore access
            // to earlier rows. No reader runs while the write guard is held.
            guard.mmap = Some(unsafe { Mmap::map(&guard.file)? });
            growth?;
        }

        guard.file.seek(SeekFrom::Start(offset))?;
        guard.file.write_all(payload_bytes)?;

        let new_count = guard.count.max(slot + 1);
        if new_count != guard.count {
            // Leave the old count in memory until a retry can publish the new header.
            write_header_count(&mut guard.file, new_count)?;
            guard.count = new_count;
        }
        guard.file.flush()?;

        if guard.mmap.is_none() {
            guard.mmap = Some(unsafe { Mmap::map(&guard.file)? });
        }

        Ok(())
    }

    /// Batch durability barrier before acknowledging the SQLite vector journal.
    pub(crate) fn sync_data(&self) -> Result<(), AiError> {
        self.inner.read().file.sync_data()?;
        Ok(())
    }

    /// Missing backup files can leave holes below the highest mapped slot.
    /// Check the mmap directly so a health scan does not allocate per face.
    pub fn has_embedding(&self, id: u32) -> bool {
        let guard = self.inner.read();
        if u64::from(id) >= guard.count {
            return false;
        }
        let Some(mmap) = guard.mmap.as_ref() else {
            return false;
        };
        let width = self.dim * 2;
        let start = FLAT_HEADER_BYTES + id as usize * width;
        let Some(bytes) = mmap.get(start..start + width) else {
            return false;
        };
        let values = bytes_to_f16_slice(bytes);
        valid_row(values)
    }

    /// Reads and decodes slot `vector_id` as `Vec<f32>`, returning `None` if `vector_id >= count`.
    pub fn get_f32(&self, vector_id: u32) -> Option<Vec<f32>> {
        let guard = self.inner.read();
        let slot = vector_id as u64;
        if slot >= guard.count {
            return None;
        }
        let mmap = guard.mmap.as_ref()?;
        let row_bytes = self.dim * 2;
        let start = FLAT_HEADER_BYTES + (slot as usize) * row_bytes;
        let end = start + row_bytes;
        if end > mmap.len() {
            return None;
        }
        let slice_f16 = bytes_to_f16_slice(&mmap[start..end]);
        valid_row(slice_f16).then(|| slice_f16.to_f32_vec())
    }

    /// Parallel SIMD exact cosine dot-product scan over `allowed` vector IDs.
    ///
    /// Returns up to `k` `(vector_id, cosine_similarity)` pairs sorted descending by score.
    pub fn exact_top_k(
        &self,
        query_f32: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
    ) -> Vec<(u32, f32)> {
        // The non-cancellable entry point can never return Cancelled.
        self.exact_top_k_until(query_f32, allowed, k, &|| false)
            .expect("uncancellable flat search")
    }

    pub(super) fn exact_top_k_until(
        &self,
        query_f32: &[f32],
        allowed: &RoaringBitmap,
        k: usize,
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<Vec<(u32, f32)>, AiError> {
        if k == 0 || query_f32.len() != self.dim || allowed.is_empty() {
            return Ok(Vec::new());
        }
        let norm_query = l2_normalize(query_f32);
        let guard = self.inner.read();
        let Some(mmap) = guard.mmap.as_ref() else {
            return Ok(Vec::new());
        };
        let dim = self.dim;
        let row_bytes = dim * 2;
        let mmap_bytes: &[u8] = mmap;
        let mut rows = allowed.iter().take_while(|&id| u64::from(id) < guard.count);
        let mut best = Vec::new();
        // Keep a fixed amount of scratch space even for an unindexed restore
        // containing millions of keyframes. Each block contributes at most k.
        let mut ids = Vec::with_capacity(32_768.min(allowed.len() as usize));
        loop {
            if cancelled() {
                return Err(AiError::Cancelled);
            }
            ids.clear();
            ids.extend(rows.by_ref().take(32_768));
            if ids.is_empty() {
                return Ok(best);
            }
            let score_chunk = |chunk: &[u32]| {
                if cancelled() {
                    return Err(AiError::Cancelled);
                }
                let mut scratch = vec![0.0f32; dim];
                let mut local = Vec::with_capacity(chunk.len());
                for &id in chunk {
                    let start = FLAT_HEADER_BYTES + (id as usize) * row_bytes;
                    if let Some(bytes) = mmap_bytes.get(start..start + row_bytes) {
                        bytes_to_f16_slice(bytes).convert_to_f32_slice(&mut scratch);
                        let score = dot_f32(&norm_query, &scratch);
                        // A gap left by an incomplete restore is not a zero-score match.
                        if score.is_finite() && (score != 0.0 || scratch.iter().any(|x| *x != 0.0))
                        {
                            local.push((id, score));
                        }
                    }
                }
                if local.len() > k {
                    top_k_sort(&mut local, k);
                }
                Ok(local)
            };
            if let Some(pool) = search_pool(ids.len()) {
                let blocks = pool.install(|| {
                    ids.par_chunks(512)
                        .map(score_chunk)
                        .collect::<Result<Vec<_>, AiError>>()
                })?;
                best.extend(blocks.into_iter().flatten());
            } else {
                for chunk in ids.chunks(512) {
                    best.extend(score_chunk(chunk)?);
                }
            }
            top_k_sort(&mut best, k);
        }
    }
}

#[inline]
fn valid_row(values: &[f16]) -> bool {
    values.iter().any(|x| *x != f16::ZERO) && values.iter().all(|x| x.is_finite())
}

#[inline]
fn bytes_to_f16_slice(bytes: &[u8]) -> &[f16] {
    bytemuck::cast_slice(bytes)
}

pub(crate) fn top_k_sort(scored: &mut Vec<(u32, f32)>, k: usize) {
    if k == 0 {
        scored.clear();
        return;
    }
    let cmp = |a: &(u32, f32), b: &(u32, f32)| -> Ordering {
        b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
    };
    if scored.len() > k {
        scored.select_nth_unstable_by(k, cmp);
        scored.truncate(k);
    }
    scored.sort_unstable_by(cmp);
}

fn write_header(file: &mut File, dim: u32, count: u64, flags: u64) -> Result<(), AiError> {
    let mut header = [0u8; FLAT_HEADER_BYTES];
    header[0..8].copy_from_slice(&FLAT_MAGIC);
    header[8..12].copy_from_slice(&dim.to_le_bytes());
    header[12..16].copy_from_slice(&0u32.to_le_bytes());
    header[16..24].copy_from_slice(&count.to_le_bytes());
    header[24..32].copy_from_slice(&flags.to_le_bytes());
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header)?;
    Ok(())
}

fn write_header_count(file: &mut File, count: u64) -> Result<(), AiError> {
    file.seek(SeekFrom::Start(16))?;
    file.write_all(&count.to_le_bytes())?;
    Ok(())
}

fn checked_count(
    path: &Path,
    file: &mut File,
    existing_len: u64,
    dim: usize,
) -> Result<u64, AiError> {
    let row_bytes = (dim as u64) * 2;
    if existing_len < FLAT_HEADER_BYTES as u64 {
        return Err(AiError::VectorIndex(format!(
            "corrupt flat vector header in {} ({existing_len} bytes)",
            path.display()
        )));
    }
    let (file_dim, file_count) = read_header(file)?;
    if file_dim as usize != dim {
        return Err(AiError::VectorIndex(format!(
            "dimension mismatch in {}: expected {dim}, found {file_dim}",
            path.display()
        )));
    }
    // Never extend a truncated store with silent zero embeddings.
    // Spare preallocated space is optional in portable backups.
    if file_count > (existing_len - FLAT_HEADER_BYTES as u64) / row_bytes
        || file_count > u64::from(u32::MAX) + 1
    {
        return Err(AiError::VectorIndex(format!(
                    "truncated vector data in {}. Restore the matching analysis backup before opening this library.",path.display()
                )));
    }
    Ok(file_count)
}

/// A diagnostics or duplicate scan must not create an index, pin a full mmap,
/// or prevent the live writer from extending the file on Windows.
pub(super) struct FlatReader {
    file: std::io::BufReader<File>,
    next: u64,
    count: u64,
    row: Vec<f16>,
}

impl FlatReader {
    pub(super) fn open(path: &Path, dim: usize) -> Result<Self, AiError> {
        if dim == 0 {
            return Err(AiError::InvalidInput("vector dimension must be > 0".into()));
        }
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let count = checked_count(path, &mut file, len, dim)?;
        Ok(Self {
            file: std::io::BufReader::new(file),
            next: 0,
            count,
            row: vec![f16::ZERO; dim],
        })
    }

    // The validated slot count is frozen when the reader opens. Reuse one
    // row buffer and stream sequential health checks without extra seeks.
    pub(super) fn read<T>(
        &mut self,
        id: u32,
        extract: impl FnOnce(&[f16]) -> T,
    ) -> std::io::Result<Option<T>> {
        let slot = u64::from(id);
        if slot >= self.count {
            return Ok(None);
        }
        if self.next != slot {
            let offset = FLAT_HEADER_BYTES as u64 + slot * self.row.len() as u64 * 2;
            self.file.seek(SeekFrom::Start(offset))?;
        }
        self.next = u64::MAX;
        self.file
            .read_exact(bytemuck::cast_slice_mut(&mut self.row))?;
        self.next = slot + 1;
        if !valid_row(&self.row) {
            return Ok(None);
        }
        Ok(Some(extract(&self.row)))
    }
}

fn read_header(file: &mut File) -> Result<(u32, u64), AiError> {
    let mut header = [0u8; FLAT_HEADER_BYTES];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    if header[0..8] != FLAT_MAGIC {
        return Err(AiError::VectorIndex(
            "invalid flat vector store magic header".to_string(),
        ));
    }
    let dim = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
    let count = u64::from_le_bytes(header[16..24].try_into().expect("8 bytes"));
    Ok((dim, count))
}

#[cfg(test)]
mod dot_tests {
    use super::dot_f32;

    #[test]
    fn searches_finish_while_index_workers_are_busy() {
        use super::FlatVectorStore;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let store = FlatVectorStore::open(&dir.path().join("search.f16"), 4).unwrap();
        let query = [1., 0., 0., 0.];
        store.write_vector(1, &query).unwrap();
        store.write_vector(8191, &query).unwrap();
        let small = (0..400).collect();
        let large = (0..8192).collect();
        let active = AtomicUsize::new(0);
        let done = AtomicBool::new(false);
        let (ready, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            // Simulate a rebuild without a timing race or a large on-disk graph.
            // The timeout only frees the workers on a regression.
            let work = scope.spawn(|| {
                crate::bounded_compute(|| {
                    rayon::broadcast(|ctx| {
                        if active.fetch_add(1, Ordering::AcqRel) + 1 == ctx.num_threads() {
                            let _ = ready.send(());
                        }
                        let start = Instant::now();
                        while !done.load(Ordering::Acquire)
                            && start.elapsed() < Duration::from_secs(5)
                        {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        done.load(Ordering::Acquire)
                    })
                })
            });
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            let started = Instant::now();
            let recent = store.exact_top_k(&query, &small, 2);
            let first = started.elapsed();
            let filtered = store.exact_top_k(&query, &large, 2);
            let both = started.elapsed();
            done.store(true, Ordering::Release);
            let stayed_busy = work.join().unwrap().into_iter().all(|ok| ok);
            println!(
                "[workers] Recent {first:?}, both {both:?}, completed during rebuild {stayed_busy}"
            );
            assert_eq!(recent, vec![(1, 1.)]);
            assert_eq!(filtered, vec![(1, 1.), (8191, 1.)]);
            assert!(stayed_busy, "search had to wait for the index worker pool");
        });
    }

    #[test]
    fn failed_growth_restores_mapping_and_sparse_search_skips_empty_slots() {
        use super::{File, FlatVectorStore, CHUNK_VECTORS};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.f16");
        let store = FlatVectorStore::open(&path, 4).unwrap();
        store.write_vector(3, &[1., 0., 0., 0.]).unwrap();
        // A read-only handle deterministically rejects set_len on both desktop OSes.
        store.inner.write().file = File::open(path).unwrap();
        assert!(store
            .write_vector(CHUNK_VECTORS as u32, &[0., 1., 0., 0.])
            .is_err());
        assert_eq!(store.count(), 4);
        assert_eq!(store.get_f32(3).unwrap(), [1., 0., 0., 0.]);
        assert!(store.get_f32(1).is_none());
        let allowed = (0..5).collect();
        assert_eq!(
            store.exact_top_k(&[0., 1., 0., 0.], &allowed, 5),
            vec![(3, 0.)]
        );
    }

    #[test]
    fn dot_matches_scalar_for_face_and_unaligned_vectors() {
        for n in [0, 1, 7, 15, 16, 17, 127, 512, 768, 1152] {
            let x = (0..n).map(|i| (i as f32).sin()).collect::<Vec<_>>();
            let y = (0..n + 3)
                .map(|i| (0.31 * i as f32).cos())
                .collect::<Vec<_>>();
            let accurate = x
                .iter()
                .zip(&y)
                .map(|(&a, &b)| f64::from(a) * f64::from(b))
                .sum::<f64>();
            assert!((f64::from(dot_f32(&x, &y)) - accurate).abs() < 1e-4);
            assert_eq!(dot_f32(&y, &x), dot_f32(&x, &y));
        }
    }
}
