use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use truongphoto_ai::{AiError, AiPipeline, HybridVectorIndex};
use truongphoto_core::{AiQueueStats, AiTier, StoragePaths};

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
            map.clear();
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

/// Last queue counters: database generation, tiers, when they were computed, the counters.
type QueueStatsMemo = Option<(u64, AiTier, Option<AiTier>, Instant, AiQueueStats)>;

/// While analysis runs, queue counters this recent are reused even though every batch changes
/// the database (counting scans the whole library).
const QUEUE_STATS_REUSE_WHILE_ANALYSING: Duration = Duration::from_secs(30);

/// Where face grouping left off in this process (the first run after start looks at everything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaceGroupingMark {
    /// Unassigned faces up to this vector id were already matched against known people.
    pub matched_through: u32,
    /// The unassigned faces left after the last run (see `face_set_fingerprint`): if nothing
    /// changed since, a new run would find nothing either.
    pub leftover: (u64, u64, u32),
}

/// Identifies a set of face vector ids: `(count, mixed sum, highest id)`.
pub fn face_set_fingerprint(vids: impl IntoIterator<Item = u32>) -> (u64, u64, u32) {
    vids.into_iter().fold((0, 0, 0), |(count, sum, max), vid| {
        (
            count + 1,
            sum.wrapping_add(u64::from(vid).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
            max.max(vid),
        )
    })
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

/// Coordinates local AI inference pipelines, per-tier hybrid vector indices,
/// active model download cancellation tokens, and Stage 2 background worker wakeups.
pub struct AiCoordinator {
    pipeline: Arc<AiPipeline>,
    vectors_dir: PathBuf,
    models_dir: PathBuf,
    vision_indices: RwLock<HashMap<AiTier, Arc<HybridVectorIndex>>>,
    faces_index: Arc<HybridVectorIndex>,
    downloads: Mutex<HashMap<String, CancellationToken>>,
    decode_backoff: Mutex<DecodeBackoff>,
    /// Last queue counters and the database generation they were computed at.
    queue_stats_memo: Mutex<QueueStatsMemo>,
    /// Where face grouping left off (`None` until the first run in this process).
    pub face_grouping_mark: Mutex<Option<FaceGroupingMark>>,
    /// Bumped whenever people change (see `people_changed`), so a grouping run that started
    /// before the change doesn't store a mark that ignores it.
    people_generation: AtomicU64,
    /// Sending photos without a Smart Search embedding back for one (see `VisionRequeue`).
    pub vision_requeue: Mutex<VisionRequeue>,
    pub wake: Arc<Notify>,
    pub worker_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AiCoordinator {
    /// Constructs an `AiCoordinator` backed by the production ONNX Runtime pipeline.
    pub fn production(paths: &StoragePaths) -> Self {
        let models_dir = paths.data_dir.join("models");
        let coreml_cache_dir = paths.cache_dir.join("coreml");
        let vectors_dir = paths.data_dir.join("vectors");
        let pipeline = Arc::new(AiPipeline::production(&models_dir, &coreml_cache_dir));
        Self::new(vectors_dir, models_dir, pipeline)
    }

    /// Constructs an `AiCoordinator` with a caller-supplied `AiPipeline`.
    pub fn new(vectors_dir: PathBuf, models_dir: PathBuf, pipeline: Arc<AiPipeline>) -> Self {
        let faces_index = Arc::new(
            HybridVectorIndex::open(&vectors_dir, "faces", FACE_VECTOR_DIM)
                .expect("failed to open faces HybridVectorIndex"),
        );

        Self {
            pipeline,
            vectors_dir,
            models_dir,
            vision_indices: RwLock::new(HashMap::new()),
            faces_index,
            downloads: Mutex::new(HashMap::new()),
            decode_backoff: Mutex::new(HashMap::new()),
            queue_stats_memo: Mutex::new(None),
            face_grouping_mark: Mutex::new(None),
            people_generation: AtomicU64::new(0),
            vision_requeue: Mutex::new(VisionRequeue::Due),
            wake: Arc::new(Notify::new()),
            worker_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Returns the active `AiPipeline`.
    pub fn pipeline(&self) -> &Arc<AiPipeline> {
        &self.pipeline
    }

    /// Returns the local ONNX models root directory.
    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    /// Returns the hybrid vector storage root directory (`<data_dir>/vectors`).
    pub fn vectors_dir(&self) -> &Path {
        &self.vectors_dir
    }

    /// Returns the `512`-dim faces `HybridVectorIndex`.
    pub fn faces_index(&self) -> &Arc<HybridVectorIndex> {
        &self.faces_index
    }

    /// Lazily opens and caches the `HybridVectorIndex` for `tier`.
    pub fn vision_index(&self, tier: AiTier) -> Result<Arc<HybridVectorIndex>, AiError> {
        if let Some(idx) = self.vision_indices.read().get(&tier) {
            return Ok(Arc::clone(idx));
        }

        let mut guard = self.vision_indices.write();
        if let Some(idx) = guard.get(&tier) {
            return Ok(Arc::clone(idx));
        }

        let opened = Arc::new(HybridVectorIndex::open(
            &self.vectors_dir,
            tier_index_name(tier),
            tier.dim(),
        )?);
        guard.insert(tier, Arc::clone(&opened));
        Ok(opened)
    }

    /// Whether `tier`'s vector index is open in this process.
    pub fn is_vision_index_open(&self, tier: AiTier) -> bool {
        self.vision_indices.read().contains_key(&tier)
    }

    /// Closes `tier`'s vector index and deletes its files (after a Smart Search quality switch
    /// has moved every photo to another tier). A file still in use is left for a later switch
    /// to overwrite.
    pub fn discard_vision_index(&self, tier: AiTier) {
        self.vision_indices.write().remove(&tier);
        let name = tier_index_name(tier);
        for ext in ["usearch", "tombstones.roar", "f16"] {
            let path = self.vectors_dir.join(format!("{name}.{ext}"));
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(path = %path.display(), error = %err, "could not delete old vector index file");
                }
            }
        }
    }

    /// People were created, merged, renamed, hidden or had faces moved: the next face grouping
    /// run compares every unassigned face with the people again.
    pub fn people_changed(&self) {
        self.people_generation.fetch_add(1, Ordering::AcqRel);
        *self.face_grouping_mark.lock() = None;
    }

    /// The people generation a face grouping run starts at (see `set_face_grouping_mark`).
    pub fn people_generation(&self) -> u64 {
        self.people_generation.load(Ordering::Acquire)
    }

    /// Stores where a face grouping run that started at `generation` left off, unless people
    /// changed while it ran.
    pub fn set_face_grouping_mark(&self, generation: u64, mark: Option<FaceGroupingMark>) {
        let mut guard = self.face_grouping_mark.lock();
        if self.people_generation.load(Ordering::Acquire) == generation {
            *guard = mark;
        }
    }

    /// Wakes the Stage 2 background indexing worker.
    pub fn notify_work(&self) {
        self.wake.notify_one();
    }

    /// Registers an active download cancellation token for `model_id`.
    /// Returns `false` if a download for `model_id` is already in progress.
    pub fn try_register_download(&self, model_id: &str, token: CancellationToken) -> bool {
        let mut guard = self.downloads.lock();
        if guard.contains_key(model_id) {
            return false;
        }
        guard.insert(model_id.to_string(), token);
        true
    }

    /// Returns `true` if a download for `model_id` is currently tracked as active.
    pub fn is_downloading(&self, model_id: &str) -> bool {
        self.downloads.lock().contains_key(model_id)
    }

    /// Cancels an active download for `model_id`, returning `true` if one was active.
    pub fn cancel_download(&self, model_id: &str) -> bool {
        let token = self.downloads.lock().remove(model_id);
        if let Some(tok) = token {
            tok.cancel();
            true
        } else {
            false
        }
    }

    /// Clears tracking for a finished/failed/cancelled download.
    pub fn finish_download(&self, model_id: &str) {
        self.downloads.lock().remove(model_id);
    }

    /// Returns `true` if `asset_id` recently failed Stage 2 decoding and is still in backoff.
    pub fn is_decode_backed_off(&self, asset_id: &str) -> bool {
        let now = Instant::now();
        self.decode_backoff
            .lock()
            .get(asset_id)
            .is_some_and(|&(_, _, until)| now < until)
    }

    /// Records a Stage 2 decode failure with exponential backoff (60s -> 300s -> 900s -> 3600s)
    /// so corrupt files do not starve valid pending assets behind them in the queue. The count
    /// is kept after the backoff ends so repeated failures escalate; returns the new count.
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

    /// Returns the number of assets currently in active decode-failure backoff.
    pub fn decode_backoff_len(&self) -> usize {
        let now = Instant::now();
        self.decode_backoff
            .lock()
            .values()
            .filter(|(_, _, until)| *until > now)
            .count()
    }

    /// Returns how many consecutive decode failures have been recorded for `asset_id`.
    pub fn decode_failure_count(&self, asset_id: &str) -> u32 {
        self.decode_backoff
            .lock()
            .get(asset_id)
            .map_or(0, |&(count, _, _)| count)
    }

    /// Queue counters remembered for this tier pair at database `generation`, or (with
    /// `analysing`, when every batch changes the database) computed in the last 30 seconds.
    pub fn cached_queue_stats(
        &self,
        generation: u64,
        active: AiTier,
        staging: Option<AiTier>,
        analysing: bool,
    ) -> Option<AiQueueStats> {
        match *self.queue_stats_memo.lock() {
            Some((g, a, s, at, stats))
                if a == active
                    && s == staging
                    && (g == generation
                        || (analysing && at.elapsed() < QUEUE_STATS_REUSE_WHILE_ANALYSING)) =>
            {
                Some(stats)
            }
            _ => None,
        }
    }

    /// Remembers queue counters computed at database `generation`.
    pub fn store_queue_stats(
        &self,
        generation: u64,
        active: AiTier,
        staging: Option<AiTier>,
        stats: AiQueueStats,
    ) {
        *self.queue_stats_memo.lock() = Some((generation, active, staging, Instant::now(), stats));
    }

    /// Clears all in-memory AI runtime caches and CPU-fallback latches (e.g. after model delete/install).
    pub fn clear_runtime_caches(&self) {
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
        for (_, token) in self.downloads.lock().drain() {
            token.cancel();
        }
        self.pipeline.ort.evict_all_sessions();
        self.pipeline.chat.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn people_changes_reset_face_grouping() {
        let tmp = std::env::temp_dir().join(format!("tp-coord-{}", std::process::id()));
        let ai = AiCoordinator::new(
            tmp.join("vectors"),
            tmp.join("models"),
            Arc::new(AiPipeline::deterministic_test()),
        );
        let mark = FaceGroupingMark {
            matched_through: 7,
            leftover: (1, 2, 7),
        };
        let generation = ai.people_generation();
        ai.set_face_grouping_mark(generation, Some(mark));
        assert_eq!(*ai.face_grouping_mark.lock(), Some(mark));
        ai.people_changed();
        assert_eq!(*ai.face_grouping_mark.lock(), None);
        // A run that started before the change doesn't store its stale mark.
        ai.set_face_grouping_mark(generation, Some(mark));
        assert_eq!(*ai.face_grouping_mark.lock(), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
