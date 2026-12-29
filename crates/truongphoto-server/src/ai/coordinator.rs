use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use truongphoto_ai::{AiError, AiPipeline, HybridVectorIndex};
use truongphoto_core::{AiTier, StoragePaths};
use truongphoto_db::repo::ai::{AnalysisPosition, AnalysisQueue};

const FACE_VECTOR_DIM: usize = 512;

/// Decode failures after which the worker gives up on a photo (see `record_decode_failure`).
pub const DECODE_GIVE_UP_FAILURES: u32 = 3;
/// How long a decode failure is remembered after its backoff ends, so the next failure
/// escalates instead of starting over.
const DECODE_FAILURE_MEMORY: Duration = Duration::from_secs(6 * 3600);
const DECODE_BACKOFF_CAPACITY: usize = 4096;

/// Per asset: `(decode failures, failed tries, backoff until)`.
type DecodeBackoff = HashMap<String, (u32, u32, Instant)>;

/// Adds a failed try for `asset_id` at `now` and starts its backoff, which grows with each try.
/// Only real decode failures (`counts`) count towards giving up; a file that can't be reached
/// right now (drive offline, asleep or too slow) only backs off. Returns the decode failures.
fn record_failure(map: &mut DecodeBackoff, asset_id: &str, now: Instant, counts: bool) -> u32 {
    if map.len() >= DECODE_BACKOFF_CAPACITY && !map.contains_key(asset_id) {
        map.retain(|_, (_, _, until)| *until + DECODE_FAILURE_MEMORY > now);
        if map.len() >= DECODE_BACKOFF_CAPACITY {
            map.retain(|_, (_, _, until)| *until > now);
        }
        if map.len() >= DECODE_BACKOFF_CAPACITY {
            // Keep the rest of the active retry schedule if a whole drive is offline.
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, _, until))| *until)
                .map(|(id, _)| id.clone())
            {
                map.remove(&oldest);
            }
        }
    }
    let (failures, tries) = map
        .get(asset_id)
        .map_or((0, 0), |&(failures, tries, _)| (failures, tries));
    let failures = if counts {
        failures.saturating_add(1)
    } else {
        failures
    };
    let tries = tries.saturating_add(1);
    let secs = match tries {
        1 => 60,
        2 => 300,
        3 => 900,
        _ => 3600,
    };
    map.insert(
        asset_id.to_string(),
        (failures, tries, now + Duration::from_secs(secs)),
    );
    failures
}

/// Where sending analysed photos without a Smart Search embedding back for one stands. They go
/// back a chunk at a time, the next only once the vision model worked, so a vision model that
/// fails at run time doesn't send the whole library through analysis again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisionRequeue {
    /// The next batch sends a chunk back (at start, after a model install).
    Due,
    /// A chunk was sent back for this tier; the next goes once the vision model worked.
    Sent { tier: AiTier, vision_worked: bool },
    /// Nothing left for this tier, or the vision model failed: wait for an install, a tier
    /// change or a restart.
    Stopped(AiTier),
}

impl VisionRequeue {
    /// Whether another chunk should be sent back for `active_tier` now.
    pub fn due_for(self, active_tier: AiTier) -> bool {
        match self {
            Self::Due => true,
            Self::Sent {
                tier,
                vision_worked,
            } => tier != active_tier || vision_worked,
            Self::Stopped(tier) => tier != active_tier,
        }
    }

    /// Notes whether the vision model worked on a photo while a chunk is out.
    pub fn note_vision(&mut self, worked: bool) {
        if let Self::Sent { tier, .. } = *self {
            *self = if worked {
                Self::Sent {
                    tier,
                    vision_worked: true,
                }
            } else {
                Self::Stopped(tier)
            };
        }
    }
}

fn tier_index_name(tier: AiTier) -> &'static str {
    match tier {
        AiTier::Tier1 => "vision_tier1",
        AiTier::Tier2 => "vision_tier2",
        AiTier::Tier3 => "vision_tier3",
    }
}

/// The most recent consumer chooses the applicable idle policy. An active
/// reader or a retained flat-store writer always wins over either timeout.
struct VisionIndex {
    data: Arc<HybridVectorIndex>,
    accessed: Instant,
    chat: bool,
}

impl VisionIndex {
    fn expired(&self, timeout: Duration, chat_only: bool, release: Option<Instant>) -> bool {
        (release.is_some_and(|requested| self.accessed <= requested)
            || ((!chat_only || self.chat) && self.accessed.elapsed() >= timeout))
            && AiCoordinator::unused(&self.data)
    }
}

/// Coordinates local AI inference pipelines, per-tier hybrid vector indices,
/// active model download cancellation tokens, and Stage 2 background worker wakeups.
pub struct AiCoordinator {
    pipeline: Arc<AiPipeline>,
    vectors_dir: PathBuf,
    models_dir: PathBuf,
    vision_indices: RwLock<HashMap<AiTier, VisionIndex>>,
    last_face_grouping: Mutex<Instant>,
    // A live reader may outlast an explicit Unload. Retry when it drops,
    // but never evict a graph acquired again after that request.
    graph_release: Mutex<Option<Instant>>,
    faces_index: Arc<HybridVectorIndex>,
    pub(crate) downloads: Arc<super::downloads::Downloads>,
    decode_backoff: Mutex<DecodeBackoff>,
    pub vision_requeue: Mutex<VisionRequeue>,
    pub(crate) cursor: Mutex<Option<(AnalysisQueue, AnalysisPosition)>>,
    pub wake: Arc<Notify>,
    compact_retry: Mutex<Option<Instant>>,
    pub auto_merge: Mutex<(Option<Instant>, bool)>,
    pub pending_faces: std::sync::atomic::AtomicBool,
    /// The worker lock covers journal writes and compaction. Cleanup from
    /// folder removal, scans or Trash runs outside that lock. Prevent those
    /// later tombstones from leaking into an earlier paired snapshot.
    pub(crate) vector_cleanup: Arc<tokio::sync::RwLock<()>>,
    pub worker_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AiCoordinator {
    /// Constructs an `AiCoordinator` backed by the production ONNX Runtime pipeline.
    pub fn production(paths: &StoragePaths) -> Result<Self, AiError> {
        let models_dir = paths.models_dir.clone();
        let coreml_cache_dir = paths.cache_dir.join("coreml");
        let vectors_dir = paths.vectors_dir.clone();
        let pipeline = Arc::new(AiPipeline::production(&models_dir, &coreml_cache_dir));
        Self::try_new(vectors_dir, models_dir, pipeline)
    }

    /// Constructs an `AiCoordinator` with a caller-supplied `AiPipeline`.
    pub fn new(vectors_dir: PathBuf, models_dir: PathBuf, pipeline: Arc<AiPipeline>) -> Self {
        Self::try_new(vectors_dir, models_dir, pipeline).expect("test face index")
    }

    fn try_new(
        vectors_dir: PathBuf,
        models_dir: PathBuf,
        pipeline: Arc<AiPipeline>,
    ) -> Result<Self, AiError> {
        let faces_index = Arc::new(HybridVectorIndex::open_deferred(
            &vectors_dir,
            "faces",
            FACE_VECTOR_DIM,
        )?);
        Ok(Self {
            pipeline,
            vectors_dir,
            models_dir,
            vision_indices: RwLock::new(HashMap::new()),
            last_face_grouping: Mutex::new(Instant::now()),
            graph_release: Mutex::new(None),
            faces_index,
            downloads: Arc::default(),
            decode_backoff: Mutex::new(HashMap::new()),
            vision_requeue: Mutex::new(VisionRequeue::Due),
            cursor: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            compact_retry: Mutex::new(None),
            auto_merge: Mutex::new((None, false)),
            pending_faces: std::sync::atomic::AtomicBool::new(false),
            vector_cleanup: Arc::default(),
            worker_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub(crate) async fn lock_vector_snapshot(
        &self,
    ) -> (
        tokio::sync::OwnedMutexGuard<()>,
        tokio::sync::OwnedRwLockWriteGuard<()>,
    ) {
        let worker = self.worker_lock.clone().lock_owned().await;
        let cleanup = self.vector_cleanup.clone().write_owned().await;
        (worker, cleanup)
    }

    /// Returns the active `AiPipeline`.
    pub fn pipeline(&self) -> &Arc<AiPipeline> {
        &self.pipeline
    }

    /// Returns the local ONNX models root directory.
    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    /// Returns the vector directory for the active library layout.
    pub fn vectors_dir(&self) -> &Path {
        &self.vectors_dir
    }

    /// Returns the `512`-dim faces `HybridVectorIndex`.
    pub fn faces_index(&self) -> &Arc<HybridVectorIndex> {
        &self.faces_index
    }

    /// An idle tick has no reason to map an existing graph and replay its
    /// vectors. Check an already-open index or a restored store missing its
    /// derived graph. Damaged graphs are validated on first real use.
    pub(super) fn vision_needs_maintenance(&self, tier: AiTier) -> bool {
        let Some(cache) = self.vision_indices.try_read() else {
            return false;
        };
        if let Some(index) = cache.get(&tier) {
            return index.data.needs_compaction();
        }
        drop(cache);
        let name = tier_index_name(tier);
        let file = self.vectors_dir.join(format!("{name}.f16"));
        let min_size = truongphoto_ai::vector::FLAT_HEADER_BYTES
            + tier.dim() * 2 * truongphoto_ai::vector::DELTA_COMPACT_THRESHOLD;
        file.metadata().is_ok_and(|m| m.len() >= min_size as u64)
            && !self.vectors_dir.join(format!("{name}.usearch")).is_file()
    }

    /// Share one writer per tier. Opening the flat store for cleanup, journal
    /// replay or a narrow search must never build or map a search graph.
    pub fn vision_index(&self, tier: AiTier) -> Result<Arc<HybridVectorIndex>, AiError> {
        self.vision_for_search(tier, false)
    }

    pub(crate) fn vision_for_search(
        &self,
        tier: AiTier,
        chat: bool,
    ) -> Result<Arc<HybridVectorIndex>, AiError> {
        let mut guard = self.vision_indices.write();
        if let Some(idx) = guard.get_mut(&tier) {
            idx.accessed = Instant::now();
            idx.chat = chat;
            return Ok(Arc::clone(&idx.data));
        }

        let opened = Arc::new(HybridVectorIndex::open_deferred(
            &self.vectors_dir,
            tier_index_name(tier),
            tier.dim(),
        )?);
        guard.insert(
            tier,
            VisionIndex {
                data: Arc::clone(&opened),
                accessed: Instant::now(),
                chat,
            },
        );
        Ok(opened)
    }

    fn unused(index: &Arc<HybridVectorIndex>) -> bool {
        Arc::strong_count(index) == 1 && Arc::strong_count(index.flat()) == 1
    }

    pub(crate) fn has_idle_graph(&self) -> bool {
        (Self::unused(&self.faces_index) && self.faces_index.graph_loaded())
            || self
                .vision_indices
                .try_read()
                .is_some_and(|indices| indices.values().any(|idx| Self::unused(&idx.data)))
    }

    /// Unmap the search graph and its in-memory delta. Leave the persistent
    /// files intact, and keep the single shared writer for every index in use.
    pub(crate) fn release_idle_graphs(&self) {
        *self.graph_release.lock() = Some(Instant::now());
        self.evict_idle_graphs(Duration::MAX, false);
    }

    pub(super) fn note_face_grouping(&self) {
        *self.last_face_grouping.lock() = Instant::now();
    }

    pub(super) fn graph_release_due(&self, timeout: Duration) -> bool {
        let release = *self.graph_release.lock();
        (release.is_some_and(|requested| *self.last_face_grouping.lock() <= requested)
            && Self::unused(&self.faces_index)
            && self.faces_index.graph_loaded())
            || self.vision_indices.try_read().is_some_and(|cache| {
                cache
                    .values()
                    .any(|item| item.expired(timeout, true, release))
            })
    }

    pub(super) fn evict_idle_graphs(&self, timeout: Duration, chat_only: bool) {
        let release = *self.graph_release.lock();
        if Self::unused(&self.faces_index) {
            let last = *self.last_face_grouping.lock();
            if release.is_some_and(|requested| last <= requested)
                || (!chat_only && last.elapsed() >= timeout)
            {
                self.faces_index.release_graph();
            }
        }
        if let Some(mut indices) = self.vision_indices.try_write() {
            // Re-check last access under the same lock used by readers.
            indices.retain(|_, item| !item.expired(timeout, chat_only, release));
        }
    }

    /// Called under the worker lock after all mappings for the superseded
    /// tier have been removed. An in-progress search may still own its index.
    pub(super) fn retire_vision_index(&self, tier: AiTier) {
        let mut indices = self.vision_indices.write();
        if indices
            .get(&tier)
            .is_some_and(|idx| !Self::unused(&idx.data))
        {
            return;
        }
        indices.remove(&tier);
        let name = tier_index_name(tier);
        for ext in ["usearch", "tombstones.roar", "f16"] {
            let path = self.vectors_dir.join(format!("{name}.{ext}"));
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(path = %path.display(), error = %e, "could not retire old search index");
                    break;
                }
            }
        }
    }

    pub fn reset_retries(&self) {
        self.decode_backoff.lock().clear();
        self.compact_retry.lock().take();
        self.cursor.lock().take();
        *self.vision_requeue.lock() = VisionRequeue::Due;
    }

    /// Wakes the Stage 2 background indexing worker.
    pub fn notify_work(&self) {
        self.wake.notify_one();
    }

    /// Returns `true` if `asset_id` recently failed Stage 2 decoding and is still in backoff.
    pub fn is_decode_backed_off(&self, asset_id: &str) -> bool {
        // Expiry makes a retry eligible. Only success resets its failure count.
        self.decode_backoff
            .lock()
            .get(asset_id)
            .is_some_and(|(_, _, until)| Instant::now() < *until)
    }

    /// Records a Stage 2 decode failure with exponential backoff (60s -> 300s -> 900s -> 3600s)
    /// so corrupt files do not starve valid pending assets behind them in the queue.
    pub fn record_decode_failure(&self, asset_id: &str) -> u32 {
        record_failure(
            &mut self.decode_backoff.lock(),
            asset_id,
            Instant::now(),
            true,
        )
    }

    /// Backs off an asset whose file can't be reached right now (drive offline, asleep or too
    /// slow) like a decode failure, without counting towards giving up on it.
    pub fn record_unreachable(&self, asset_id: &str) {
        record_failure(
            &mut self.decode_backoff.lock(),
            asset_id,
            Instant::now(),
            false,
        );
    }

    /// Number of assets currently waiting for a retry.
    pub fn decode_backoff_len(&self) -> usize {
        let now = Instant::now();
        self.decode_backoff
            .lock()
            .values()
            .filter(|(_, _, until)| *until > now)
            .count()
    }

    pub(super) fn compaction_deferred(&self) -> bool {
        self.compact_retry
            .lock()
            .is_some_and(|at| at > Instant::now())
    }

    // Rebuilding a large graph can take minutes. Do not restart it between
    // adjacent chat turns or shorten the backoff for a real I/O failure.
    pub(super) fn defer_compaction(&self, pause: Duration) {
        let until = Instant::now() + pause;
        let mut next = self.compact_retry.lock();
        *next = Some(next.map_or(until, |at| at.max(until)));
    }

    pub fn next_retry(&self) -> Option<Instant> {
        let now = Instant::now();
        let compact = *self.compact_retry.lock();
        self.decode_backoff
            .lock()
            .values()
            .map(|(_, _, until)| *until)
            .chain(compact)
            .filter(|until| *until > now)
            .min()
    }

    /// Number of consecutive failures, including a retry which is now due.
    pub fn decode_failure_count(&self, asset_id: &str) -> u32 {
        self.decode_backoff
            .lock()
            .get(asset_id)
            .map_or(0, |&(count, _, _)| count)
    }

    /// Clears all in-memory AI runtime caches and CPU-fallback latches (e.g. after model delete/install).
    pub fn clear_runtime_caches(&self) {
        self.release_idle_graphs();
        let _ = self.pipeline.ort.evict_all_sessions();
        self.pipeline.ort.clear_cpu_fallbacks();
        self.pipeline.vision.clear_caches();
        self.pipeline.ocr.clear_caches();
        self.pipeline.chat.clear_cpu_fallback();
    }

    /// Clears any decode failure backoff entry once an asset decodes successfully.
    pub fn clear_decode_failure(&self, asset_id: &str) {
        self.decode_backoff.lock().remove(asset_id);
    }

    /// Cancels active downloads, evicts all ONNX Runtime and Chat sessions,
    /// and ensures vector index state is clean for shutdown.
    /// (`HybridVectorIndex` persists `.tombstones.roar` atomically on every mutation.)
    pub fn shutdown(&self) {
        self.downloads.shutdown();
        self.pipeline.ort.evict_all_sessions();
        self.pipeline.chat.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_uses_the_same_ai_files_as_the_library_layout() {
        let root = tempfile::tempdir().unwrap();
        for paths in [
            StoragePaths::shared(root.path().join("shared")),
            StoragePaths::legacy(root.path().join("legacy")),
        ] {
            let mut vector = vec![0.; FACE_VECTOR_DIM];
            vector[0] = 1.;
            {
                let existing =
                    HybridVectorIndex::open(&paths.vectors_dir, "faces", FACE_VECTOR_DIM).unwrap();
                existing.add(0, &vector).unwrap();
                existing.sync_data().unwrap();
            }
            let ai = AiCoordinator::production(&paths).unwrap();
            assert_eq!(ai.models_dir(), paths.models_dir.as_path());
            assert_eq!(ai.vectors_dir(), paths.vectors_dir.as_path());
            assert!(ai.faces_index().has_embedding(0));
            assert!(!ai.faces_index().graph_loaded());
            assert_eq!(
                ai.vision_index(AiTier::Tier1)
                    .unwrap()
                    .flat()
                    .path()
                    .parent(),
                Some(paths.vectors_dir.as_path())
            );
        }
    }

    #[test]
    fn decode_failures_escalate_after_backoff_ends() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        assert_eq!(record_failure(&mut map, "a", t0, true), 1);
        assert_eq!(map["a"].2, t0 + Duration::from_secs(60));
        // Retried once the backoff is over: the earlier failure still counts.
        let t1 = t0 + Duration::from_secs(61);
        assert_eq!(record_failure(&mut map, "a", t1, true), 2);
        assert_eq!(map["a"].2, t1 + Duration::from_secs(300));
        let t2 = t1 + Duration::from_secs(301);
        assert_eq!(
            record_failure(&mut map, "a", t2, true),
            DECODE_GIVE_UP_FAILURES
        );
        assert_eq!(map["a"].2, t2 + Duration::from_secs(900));
    }

    #[test]
    fn unreachable_files_only_back_off() {
        let mut map = HashMap::new();
        let mut t = Instant::now();
        for _ in 0..5 {
            assert_eq!(record_failure(&mut map, "a", t, false), 0);
            t += Duration::from_secs(4000);
        }
        // Still backing off (longer each time), never counted as a bad file.
        assert_eq!(map["a"].0, 0);
        assert_eq!(
            map["a"].2,
            t - Duration::from_secs(4000) + Duration::from_secs(3600)
        );
        assert_eq!(record_failure(&mut map, "a", t, true), 1);
    }

    #[test]
    fn vision_requeue_waits_for_a_working_vision_model() {
        let t2 = AiTier::Tier2;
        let mut state = VisionRequeue::Due;
        assert!(state.due_for(t2));
        state = VisionRequeue::Sent {
            tier: t2,
            vision_worked: false,
        };
        // A chunk is out: the next waits until the vision model worked once.
        assert!(!state.due_for(t2));
        state.note_vision(true);
        assert!(state.due_for(t2));
        // The vision model failed: stop until an install, a tier change or a restart.
        state.note_vision(false);
        assert_eq!(state, VisionRequeue::Stopped(t2));
        assert!(!state.due_for(t2));
        assert!(state.due_for(AiTier::Tier3));
        // Results seen when no chunk is out change nothing.
        state.note_vision(true);
        assert_eq!(state, VisionRequeue::Stopped(t2));
    }

    #[test]
    fn release_unmaps_only_idle_graphs_and_the_next_search_reopens_saved_data() {
        let root = tempfile::tempdir().unwrap();
        let ai = AiCoordinator::new(
            root.path().to_path_buf(),
            root.path().join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        let tier = AiTier::Tier1;
        let query = ai.vision_index(tier).unwrap();
        let mut vector = vec![0.; tier.dim()];
        vector[0] = 1.;
        query.add(3, &vector).unwrap();
        let flat = Arc::clone(query.flat());
        ai.release_idle_graphs();
        assert!(Arc::ptr_eq(&query, &ai.vision_index(tier).unwrap()));
        drop(query);
        assert!(!ai.has_idle_graph());
        ai.release_idle_graphs();
        assert!(!ai.vision_indices.read().is_empty());
        drop(flat);
        assert!(ai.has_idle_graph());
        ai.clear_runtime_caches();
        assert!(ai.vision_indices.read().is_empty());
        assert!(root.path().join("vision_tier1.f16").is_file());
        assert!(ai.vision_index(tier).unwrap().has_embedding(3));
    }

    #[test]
    fn unload_retries_after_a_reader_leaves_even_if_idle_unload_is_disabled() {
        let root = tempfile::tempdir().unwrap();
        let ai = AiCoordinator::new(
            root.path().to_path_buf(),
            root.path().join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        let old = ai.vision_index(AiTier::Tier1).unwrap().flat().clone();
        let other = ai.vision_index(AiTier::Tier2).unwrap();
        ai.release_idle_graphs();
        assert!(!ai.graph_release_due(Duration::MAX));
        // A more recent user request supersedes the old Unload for Tier 2.
        drop(ai.vision_index(AiTier::Tier2).unwrap());
        drop(other);
        drop(old);
        assert!(ai.graph_release_due(Duration::MAX));
        ai.evict_idle_graphs(Duration::MAX, true);
        let cache = ai.vision_indices.read();
        assert!(!cache.contains_key(&AiTier::Tier1));
        assert!(cache.contains_key(&AiTier::Tier2));
    }

    #[test]
    fn chat_timeout_leaves_newer_searches_and_live_flat_readers_intact() {
        let root = tempfile::tempdir().unwrap();
        let ai = AiCoordinator::new(
            root.path().to_path_buf(),
            root.path().join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        let tier = AiTier::Tier1;
        let borrowed = ai.vision_for_search(tier, true).unwrap();
        let reader = borrowed.flat().clone();
        ai.evict_idle_graphs(Duration::ZERO, true);
        assert!(!ai.graph_release_due(Duration::ZERO));
        drop(borrowed);
        assert!(!ai.graph_release_due(Duration::ZERO));
        drop(reader);
        assert!(ai.graph_release_due(Duration::ZERO));
        assert!(!ai.graph_release_due(Duration::from_secs(60)));
        // Ordinary search became the last consumer while the timer was queued.
        drop(ai.vision_index(tier).unwrap());
        ai.evict_idle_graphs(Duration::ZERO, true);
        assert!(!ai.vision_indices.read().is_empty());
        drop(ai.vision_for_search(tier, true).unwrap());
        ai.evict_idle_graphs(Duration::ZERO, true);
        assert!(ai.vision_indices.read().is_empty());
    }

    #[test]
    fn interrupted_compaction_waits_without_delaying_decode_retries() {
        let root = tempfile::tempdir().unwrap();
        let ai = AiCoordinator::new(
            root.path().to_path_buf(),
            root.path().join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        assert!(!ai.compaction_deferred());
        assert_eq!(ai.next_retry(), None);
        ai.defer_compaction(Duration::from_secs(300));
        let failure = ai.next_retry().unwrap();
        ai.defer_compaction(Duration::from_secs(60));
        assert!(ai.compaction_deferred());
        assert_eq!(ai.next_retry(), Some(failure));

        ai.record_decode_failure("missing-photo");
        assert!(ai.next_retry().unwrap() < failure);
        ai.reset_retries();
        assert_eq!(ai.next_retry(), None);

        ai.defer_compaction(Duration::from_secs(60));
        assert!(ai.compaction_deferred());
        assert!(ai.next_retry().is_some());
        *ai.compact_retry.lock() = Some(Instant::now());
        assert!(!ai.compaction_deferred());
        assert_eq!(ai.next_retry(), None);
    }

    #[test]
    fn idle_maintenance_does_not_warm_existing_large_vision_graphs() {
        let root = tempfile::tempdir().unwrap();
        let ai = AiCoordinator::new(
            root.path().to_path_buf(),
            root.path().join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        let tier = AiTier::Tier1;
        assert!(!ai.vision_needs_maintenance(tier));
        let flat = std::fs::File::create(root.path().join("vision_tier1.f16")).unwrap();
        assert!(!ai.vision_needs_maintenance(tier));
        flat.set_len(
            (truongphoto_ai::vector::FLAT_HEADER_BYTES
                + tier.dim() * 2 * truongphoto_ai::vector::DELTA_COMPACT_THRESHOLD)
                as u64,
        )
        .unwrap();
        assert!(ai.vision_needs_maintenance(tier));
        std::fs::File::create(root.path().join("vision_tier1.usearch")).unwrap();
        assert!(!ai.vision_needs_maintenance(tier));
        assert!(ai.vision_indices.read().is_empty());
    }
}
