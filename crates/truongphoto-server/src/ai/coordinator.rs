use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

type QueueStatsMemo = Option<(u64, AiTier, Option<AiTier>, AiQueueStats)>;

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

    /// Queue counters remembered for this database `generation` and tier pair, if any.
    pub fn cached_queue_stats(
        &self,
        generation: u64,
        active: AiTier,
        staging: Option<AiTier>,
    ) -> Option<AiQueueStats> {
        match *self.queue_stats_memo.lock() {
            Some((g, a, s, stats)) if g == generation && a == active && s == staging => Some(stats),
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
        *self.queue_stats_memo.lock() = Some((generation, active, staging, stats));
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
}
