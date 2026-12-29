//! One chat slot per host. A detached blocking worker keeps its lease until it
//! exits, so a late Stop can never kill the next user's request.
use crate::error::AppError;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};
use tokio_util::sync::CancellationToken;
use truongphoto_ai::{chat::ChatOptions, AiPipeline};

pub const KEY: &str = "ai_resources_v1";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Gaming,
    #[default]
    Balanced,
    Maximum,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    #[default]
    Conservative,
    Balanced,
    Aggressive,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub mode: Mode,
    pub chat_idle_secs: u64,
    pub cpu_threads: u8,
    pub gpu_layers: u8,
    pub context: u32,
    pub release_on_hide: bool,
    pub prefer_direct_load: bool,
    pub min_appearances: u8,
    pub auto_merge: bool,
    pub sensitivity: Sensitivity,
    /// Minimum headroom in Balanced mode. Zero selects the adaptive default.
    pub ram_reserve_mib: u32,
    pub vram_reserve_mib: u32,
    pub auto_gaming: bool,
    pub auto_resume: bool,
    #[serde(default)]
    pub game_apps: Vec<String>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::Balanced,
            chat_idle_secs: 60,
            cpu_threads: 4,
            gpu_layers: 99,
            context: 8192,
            release_on_hide: true,
            prefer_direct_load: cfg!(windows),
            min_appearances: 3,
            auto_merge: false,
            sensitivity: Sensitivity::default(),
            ram_reserve_mib: 0,
            vram_reserve_mib: 0,
            auto_gaming: false,
            auto_resume: true,
            game_apps: vec![],
        }
    }
}
impl Policy {
    pub fn valid(&self) -> bool {
        matches!(self.context, 4096 | 8192 | 16384 | 32768)
            && matches!(self.chat_idle_secs, 0 | 30 | 60 | 300 | 900)
            && (1..=32).contains(&self.cpu_threads)
            && self.gpu_layers <= 99
            && (2..=20).contains(&self.min_appearances)
            && self.ram_reserve_mib <= 65536
            && self.vram_reserve_mib <= 32768
            && self.game_apps.len() <= 32
            && self.game_apps.iter().all(|n| {
                !n.trim().is_empty()
                    && n.trim() == n
                    && n.len() <= 140
                    && !n.contains(['/', '\\', ':'])
                    && !n.chars().any(char::is_control)
            })
    }
    pub fn ram_reserve(&self, total: u64) -> u64 {
        if self.ram_reserve_mib == 0 {
            (total / 10).clamp(1 << 30, 4 << 30)
        } else {
            u64::from(self.ram_reserve_mib) << 20
        }
    }
    pub fn vram_reserve(&self) -> u64 {
        if self.vram_reserve_mib == 0 {
            512 << 20
        } else {
            u64::from(self.vram_reserve_mib) << 20
        }
    }
    pub fn gaming(&self) -> bool {
        self.mode == Mode::Gaming
    }
    pub fn options(&self, visual: bool) -> ChatOptions {
        ChatOptions {
            gpu_layers: self.gpu_layers,
            cpu_threads: self.cpu_threads,
            context: if visual {
                self.context.max(16384)
            } else {
                self.context
            },
            visual,
            balanced: self.mode == Mode::Balanced,
            prefer_direct_load: self.prefer_direct_load
                && cfg!(windows)
                && self.mode == Mode::Balanced,
        }
    }
}

/// Keep the same model of the compute buffers for cold and resident
/// checks. The larger models also need room for longer contexts and a
/// separate image encoder workspace, on top of the projector file.
fn chat_buffers(large: bool, context: u32, projector: Option<u64>) -> u64 {
    let (fixed, per_token) = if large {
        (768 << 20, 96 << 10)
    } else {
        (512 << 20, 64 << 10)
    };
    let images = projector.map_or(0, |bytes| bytes.max(256 << 20) + (512 << 20));
    fixed + u64::from(context) * per_token + images
}

// A user override can restore CPU repacking. Allow for both the original
// mapping and the reformatted weights while the runtime is loading.
fn repack_budget(weights: u64, setting: Option<&str>) -> u64 {
    match setting {
        None => 0,
        Some(value)
            if matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            ) =>
        {
            0
        }
        Some(_) => weights,
    }
}

type QueueSample = (
    std::time::Instant,
    u64,
    Option<truongphoto_core::AiTier>,
    Option<truongphoto_core::AiTier>,
    truongphoto_core::AiQueueStats,
);

#[derive(Default)]
struct GpuCheck {
    started: Option<std::time::Instant>,
    pending: Option<tokio::task::JoinHandle<Option<super::gpu::Memory>>>,
}

#[derive(Default)]
pub struct Resources {
    pub policy: RwLock<Policy>,
    pub game: Mutex<super::gaming::GameState>,
    pub automatic: AtomicBool,
    /// Read only on inference threads. An exclusive guard drains all
    /// prior work before clearing the last ONNX sessions and tag caches.
    pub inference: RwLock<()>,
    pub release_epoch: std::sync::atomic::AtomicU64,
    pub activity: super::activity::Activity,
    /// At most one local follow-up can reuse the just-routed prompt. Every
    /// profile ID is resolved against the current caller on the next turn.
    pub pending_plan: Mutex<Option<(std::time::Instant, String, truongphoto_core::RouterPlan)>>,
    pub(crate) insights: crate::routes::insights::InsightCache,
    pub(crate) search_pages: Mutex<std::collections::VecDeque<crate::routes::search::Snapshot>>,
    // At most one timestamp per vision tier. No timers or tasks per prompt.
    chat_text: Mutex<std::collections::HashMap<truongphoto_core::AiTier, std::time::Instant>>,
    pub health_lock: Arc<tokio::sync::Mutex<()>>,
    pub dashboard: tokio::sync::Mutex<Option<QueueSample>>,
    pub available: std::sync::atomic::AtomicU64,
    pub gpu_requested: std::sync::atomic::AtomicBool,
    pub gpu: RwLock<Option<super::gpu::Memory>>,
    gpu_invalidated: AtomicBool,
    gpu_check: tokio::sync::Mutex<GpuCheck>,
    pub usage: Mutex<Option<(std::time::Instant, Option<u32>, crate::state::ProcessUsage)>>,
    analysis_paused: tokio::sync::Notify,
    pub analysis_epoch: std::sync::atomic::AtomicU64,
    pub last_reply_ms: std::sync::atomic::AtomicU64,
    pub pressure: std::sync::atomic::AtomicBool,
    pub(crate) backup_lock: Arc<tokio::sync::Mutex<crate::backup_scheduler::SnapshotRecord>>,
    pub(crate) chat_summary: Mutex<Option<crate::routes::chat::CachedSummary>>,
    pub config_lock: Arc<tokio::sync::Mutex<()>>,
    active: Mutex<Weak<Lease>>,
    // The regular two-second sweep consumes this hint. No per-tab timers or tasks.
    left_chat: AtomicBool,
    // A desktop hide during generation applies to just that turn.
    hidden_release: AtomicBool,
}

pub struct Lease {
    user: String,
    id: String,
    session: String,
    reviewing: AtomicBool,
    pub(crate) cancel: CancellationToken,
    pipeline: Arc<AiPipeline>,
}
impl Lease {
    pub(crate) fn begin_review(&self) {
        self.reviewing.store(true, Ordering::Release);
    }

    pub(crate) fn reviewing(&self) -> bool {
        self.reviewing.load(Ordering::Acquire) && !self.cancel.is_cancelled()
    }

    fn owns_review(&self, user: &str, request: &str) -> bool {
        !request.is_empty() && self.id == request && self.user == user && self.reviewing()
    }

    /// Only the first of a completed review and a skip can claim the results.
    pub(crate) fn finish_review(&self) -> bool {
        self.reviewing.swap(false, Ordering::AcqRel)
    }
}

pub struct Turn {
    pub lease: Arc<Lease>,
    finished: bool,
}
impl Turn {
    pub fn check(&self) -> Result<(), AppError> {
        if self.lease.cancel.is_cancelled() {
            Err(AppError::conflict("Request stopped."))
        } else {
            Ok(())
        }
    }
    pub fn finish(&mut self) {
        self.finished = true;
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        if !self.finished && !self.lease.cancel.is_cancelled() {
            self.lease.cancel.cancel();
            self.lease.pipeline.chat.interrupt();
        }
    }
}
impl Resources {
    /// A disconnected caller may abandon a queued change. Once admitted, the
    /// database write, memory update and any eviction must finish together.
    /// Otherwise closing a window can leave stale limits or evict a new reply.
    pub(crate) async fn configure<T: Send + 'static>(
        &self,
        change: impl std::future::Future<Output = Result<T, AppError>> + Send + 'static,
    ) -> Result<T, AppError> {
        let guard = self.config_lock.clone().lock_owned().await;
        tokio::spawn(async move {
            let _guard = guard;
            change.await
        })
        .await
        .map_err(|e| AppError::internal(format!("AI configuration task failed: {e}")))?
    }

    pub fn gaming(&self) -> bool {
        self.automatic.load(Ordering::Acquire) || self.policy.read().gaming()
    }
    pub fn constrained(&self) -> bool {
        let policy = self.policy.read();
        self.automatic.load(Ordering::Acquire)
            || policy.gaming()
            || (policy.mode == Mode::Balanced
                && self.pressure.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// A model launch or release changes the amount of memory in use.
    /// A driver call already in progress must not publish an old result.
    /// Avoid waking the GPU during unload or Gaming. The next real demand
    /// can bypass the usual sampling interval.
    pub(crate) fn invalidate_gpu_sample(&self) {
        let mut memory = self.gpu.write();
        self.gpu_invalidated.store(true, Ordering::Release);
        *memory = None;
    }

    /// Only active analysis, a server status panel, or an actual prompt
    /// may ask for driver counters. Opening Chat does not wake the GPU.
    pub async fn sample_gpu(&self, demand: bool, min_seconds: u64) {
        let mut check = self.gpu_check.lock().await;
        let gaming = self.gaming();
        let invalidated = self.gpu_invalidated.swap(false, Ordering::AcqRel);
        if gaming || invalidated || check.started.is_some_and(|at| at.elapsed().as_secs() >= 40) {
            *self.gpu.write() = None;
            check.started = None;
        }
        // Cancelling a request or timing out cannot cancel a blocking driver
        // call. Keep its handle here and never start a second one beside it.
        if check
            .pending
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        if check.started.is_none() {
            check.pending = None;
        }
        if gaming {
            self.gpu_requested.store(false, Ordering::Relaxed);
            return;
        }
        if demand
            && check.pending.is_none()
            && check
                .started
                .is_none_or(|at| at.elapsed().as_secs() >= min_seconds)
        {
            self.gpu_requested.store(false, Ordering::Relaxed);
            check.started = Some(std::time::Instant::now());
            check.pending = Some(tokio::task::spawn_blocking(super::gpu::sample));
        }
        if let Some(task) = check.pending.as_mut() {
            let limit = std::time::Duration::from_millis(350);
            if let Ok(result) = tokio::time::timeout(limit, task).await {
                check.pending = None;
                if !self.gaming() {
                    let mut memory = self.gpu.write();
                    if !self.gpu_invalidated.load(Ordering::Acquire) {
                        *memory = result.ok().flatten();
                    }
                }
            }
        }
    }

    /// Estimate the incremental cost of a cold chat start. Leave a reserve
    /// for the OS and other apps. Never count a resident model twice.
    pub fn cold_start_limited(
        &self,
        host: &truongphoto_core::HardwareInfo,
        tier: truongphoto_core::ChatTier,
        visual: bool,
        resident: bool,
    ) -> bool {
        let policy = self.policy.read();
        !resident
            && policy.mode == Mode::Balanced
            && self.exceeds_reserve(host, tier, visual, &policy)
    }

    /// An explicit alternative to Basic when the current settings would
    /// exceed headroom. Never increase GPU offload, change the tier, use
    /// CPU-only without consent or silently alter the user's saved policy.
    pub fn lighter_layers(
        &self,
        host: &truongphoto_core::HardwareInfo,
        tier: truongphoto_core::ChatTier,
    ) -> Option<u8> {
        if self.constrained() || self.available.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut p = self.policy.read().clone();
        if p.mode != Mode::Balanced || !self.exceeds_reserve(host, tier, false, &p) {
            return None;
        }
        let current = p.gpu_layers;
        p.context = 4096;
        [current, 16, 12, 8, 4]
            .into_iter()
            .filter(|&n| n <= current)
            .find(|&n| {
                p.gpu_layers = n;
                !self.exceeds_reserve(host, tier, false, &p)
            })
    }

    fn exceeds_reserve(
        &self,
        host: &truongphoto_core::HardwareInfo,
        tier: truongphoto_core::ChatTier,
        visual: bool,
        policy: &Policy,
    ) -> bool {
        let Some(spec) = tier
            .chat_model_id()
            .and_then(truongphoto_ai::find_model_spec)
        else {
            return false;
        };
        let options = policy.options(visual && tier.supports_visual_rerank());
        let weights = spec
            .files
            .first()
            .map_or(spec.approx_bytes, |f| f.approx_bytes);
        let projector = if options.visual {
            spec.files.get(1).map(|f| f.approx_bytes)
        } else {
            None
        };
        let overhead = chat_buffers(tier.is_large_model(), options.context, projector);
        let available = self.available.load(Ordering::Relaxed);
        // Partial offload still needs staging buffers and context. Budget a
        // conservative 24-layer model and allow for larger non-uniform layers.
        let gpu_weights = weights.saturating_mul(u64::from(options.gpu_layers).min(24)) / 24;
        let gpu_cost = gpu_weights + overhead;
        let repack = std::env::var("LLAMA_ARG_REPACK").ok();
        // On CPU, Smart peaked above 5.2 GiB in both 4k and 8k prompts.
        // Its file size plus the ordinary 4k buffers is only about 5 GiB.
        // Leave working space for that peak without inflating the GPU cost.
        let workspace = if tier == truongphoto_core::ChatTier::Tier2 {
            384 << 20
        } else {
            0
        };
        let ram_cost = weights + overhead + workspace + repack_budget(weights, repack.as_deref());
        let ram_low =
            available != 0 && available < ram_cost + policy.ram_reserve(host.total_ram_bytes);
        let gpu_low = options.gpu_layers > 0
            && self
                .gpu
                .read()
                .is_some_and(|m| m.free < gpu_cost + policy.vram_reserve());
        ram_low || gpu_low
    }

    /// A visual pass replaces the text process. Only budget the extra
    /// projector, context and image buffers for an already resident model.
    /// A delayed clarification can reuse a plan after the text model unloaded.
    pub fn visual_limited(
        &self,
        host: &truongphoto_core::HardwareInfo,
        tier: truongphoto_core::ChatTier,
        resident: bool,
    ) -> bool {
        if self.constrained() {
            return true;
        }
        let policy = self.policy.read();
        if policy.mode != Mode::Balanced {
            return false;
        }
        if !resident {
            return self.exceeds_reserve(host, tier, true, &policy);
        }
        let projector = tier
            .chat_model_id()
            .and_then(truongphoto_ai::find_model_spec)
            .and_then(|spec| spec.files.get(1))
            .map(|p| p.approx_bytes);
        let large = tier.is_large_model();
        let extra = chat_buffers(large, policy.options(true).context, projector)
            .saturating_sub(chat_buffers(large, policy.context, None));
        let free = self.available.load(Ordering::Relaxed);
        (free > 0 && free < extra + policy.ram_reserve(host.total_ram_bytes))
            || (policy.gpu_layers > 0
                && self
                    .gpu
                    .read()
                    .is_some_and(|m| m.free < extra + policy.vram_reserve()))
    }

    pub fn interrupt_analysis(&self) {
        self.analysis_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.analysis_paused.notify_waiters();
    }

    /// Stop optional reads promptly when Ask AI needs the machine. Register
    /// before checking the epoch to cover both queued and in-flight reads.
    /// Never wrap a write or the user's explicit operations in this helper.
    pub(crate) async fn background_read<F: std::future::Future>(
        &self,
        epoch: u64,
        work: F,
    ) -> Option<F::Output> {
        let paused = self.analysis_paused.notified();
        if self.analysis_epoch.load(Ordering::Acquire) != epoch {
            return None;
        }
        tokio::select! {
            biased;
            _ = paused => None,
            result = work => Some(result),
        }
    }

    pub fn busy(&self) -> bool {
        self.active.lock().strong_count() > 0
    }
    pub fn begin(
        &self,
        pipeline: &Arc<AiPipeline>,
        user: String,
        id: String,
        session: String,
    ) -> Result<Turn, AppError> {
        let mut active = self.active.lock();
        if active.strong_count() != 0 {
            return Err(AppError::conflict(
                "The local assistant is busy. Try again shortly.",
            ));
        }
        let options = self.policy.read().options(false);
        self.interrupt_analysis();
        pipeline.chat.prepare(options);
        let lease = Arc::new(Lease {
            user,
            id,
            session,
            pipeline: pipeline.clone(),
            reviewing: AtomicBool::new(false),
            cancel: CancellationToken::new(),
        });
        self.left_chat.store(false, Ordering::Release);
        self.clear_hidden_release();
        *active = Arc::downgrade(&lease);
        Ok(Turn {
            lease,
            finished: false,
        })
    }
    pub(crate) fn reviewing(&self, user: &str, request: &str) -> bool {
        self.active
            .lock()
            .upgrade()
            .is_some_and(|turn| turn.owns_review(user, request))
    }

    /// Search has already finished. Interrupt just the optional image
    /// comparison and keep the lease and the original matches for saving.
    pub(crate) fn skip_review(&self, user: &str, request: &str) -> bool {
        let active = self.active.lock();
        let Some(turn) = active.upgrade() else {
            return false;
        };
        if !turn.owns_review(user, request) || !turn.finish_review() {
            return false;
        }
        turn.pipeline.chat.interrupt();
        self.invalidate_gpu_sample();
        true
    }

    pub fn stop(&self, owner: Option<(&str, &str)>) -> bool {
        self.stop_when(|turn| owner.is_none_or(|(user, id)| user == turn.user && id == turn.id))
    }
    pub(crate) fn stop_session(&self, user: &str, session: &str) -> bool {
        self.stop_when(|turn| user == turn.user && session == turn.session)
    }
    fn stop_when(&self, matches: impl FnOnce(&Lease) -> bool) -> bool {
        let active = self.active.lock();
        if let Some(turn) = active.upgrade() {
            if !matches(&turn) {
                return false;
            }
            turn.cancel.cancel();
            turn.pipeline.chat.interrupt();
            self.invalidate_gpu_sample();
            true
        } else {
            false
        }
    }
    pub fn expire_previews(&self) {
        self.insights.expire(self.constrained());
        let mut summary = self.chat_summary.lock();
        if summary.as_ref().is_some_and(|s| s.expired()) {
            summary.take();
        }
        drop(summary);
        self.search_pages
            .lock()
            .retain(crate::routes::search::Snapshot::fresh);
        let mut pending = self.pending_plan.lock();
        if pending
            .as_ref()
            .is_some_and(|(at, _, _)| at.elapsed().as_secs() >= 180)
        {
            pending.take();
        }
    }
    pub fn left_chat(&self) {
        if self.policy.read().release_on_hide {
            self.left_chat.store(true, Ordering::Release);
        }
    }

    /// The desktop can hide before a web view is signed in or able to send
    /// its idle hint. Queue the same work for the next idle sweep. Never
    /// interrupt a reply, including one running on another device.
    pub fn defer_hidden_release(&self) {
        if self.policy.read().release_on_hide {
            self.hidden_release.store(true, Ordering::Release);
        }
    }

    /// An immediate release or a newer turn supersedes the queued hint.
    pub(crate) fn clear_hidden_release(&self) {
        self.hidden_release.store(false, Ordering::Release);
    }

    /// Consume at most once, on the ordinary idle sweep. Retain the lock
    /// through eviction so a new request cannot start in between.
    pub(super) fn take_hidden_release(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if !self.hidden_release.load(Ordering::Acquire) || self.busy() {
            return None;
        }
        let guard = self.config_lock.try_lock().ok()?;
        if self.hidden_release.swap(false, Ordering::AcqRel) && self.policy.read().release_on_hide {
            Some(guard)
        } else {
            None
        }
    }

    pub(super) fn idle_timeout(&self, fullscreen: bool) -> std::time::Duration {
        if self.constrained() {
            return std::time::Duration::ZERO;
        }
        let policy = self.policy.read();
        let seconds =
            if fullscreen || (policy.release_on_hide && self.left_chat.load(Ordering::Acquire)) {
                policy.chat_idle_secs.min(30)
            } else {
                policy.chat_idle_secs
            };
        std::time::Duration::from_secs(seconds)
    }

    pub(crate) fn note_text_inference(
        &self,
        tier: truongphoto_core::AiTier,
        used: std::time::Instant,
    ) {
        if self.policy.read().mode == Mode::Balanced {
            self.chat_text.lock().insert(tier, used);
        }
    }

    pub(super) fn text_release_due(&self, fullscreen: bool) -> bool {
        let timeout = self.idle_timeout(fullscreen);
        self.chat_text
            .lock()
            .values()
            .any(|used| used.elapsed() >= timeout)
    }

    fn take_idle_text(
        &self,
        timeout: std::time::Duration,
    ) -> Vec<(truongphoto_core::AiTier, std::time::Instant)> {
        self.chat_text
            .lock()
            .extract_if(|_, used| used.elapsed() >= timeout)
            .collect()
    }

    // These callers run on blocking workers. The last monitor sample can
    // still include several GiB of weights for up to five seconds after
    // exit. Refresh RAM alone before the next cold start is evaluated.
    pub(crate) fn evict_chat(&self, pipeline: &AiPipeline, timeout: std::time::Duration) {
        if pipeline.chat.evict_idle(timeout) > 0 {
            self.invalidate_gpu_sample();
            self.refresh_available_ram();
        }
    }

    pub(crate) fn refresh_available_ram(&self) {
        use sysinfo::{MemoryRefreshKind, RefreshKind, System};
        let sys = System::new_with_specifics(
            RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
        );
        let available = sys.available_memory();
        if available != 0 {
            self.available.store(available, Ordering::Relaxed);
        }
    }

    pub(crate) fn release_chat_text(&self, pipeline: &AiPipeline) {
        for (tier, used) in self.take_idle_text(std::time::Duration::ZERO) {
            pipeline.ort.evict_text_if_unchanged(tier, used);
        }
    }

    pub fn idle_evict(&self, pipeline: &AiPipeline, fullscreen: bool) {
        // Serialize with begin/config changes without blocking status or Stop
        // on a child process which is still being reaped.
        let Ok(_guard) = self.config_lock.try_lock() else {
            return;
        };
        if !self.busy() {
            let timeout = self.idle_timeout(fullscreen);
            self.evict_chat(pipeline, timeout);
            let due = self.take_idle_text(timeout);
            drop(_guard);
            for (tier, used) in due {
                pipeline.ort.evict_text_if_unchanged(tier, used);
            }
        }
    }
}

impl Resources {
    /// Headroom estimate for an additional chat model, never an installation
    /// instruction. Use a conservative allowance for context and the runtime.
    pub fn suggested_tier(
        &self,
        host: &truongphoto_core::HardwareInfo,
    ) -> truongphoto_core::ChatTier {
        use truongphoto_core::ChatTier::*;
        let available = self.available.load(std::sync::atomic::Ordering::Relaxed);
        if self.constrained() {
            return Tier0;
        }
        if available == 0 {
            return host.recommended_chat_tier;
        }
        let gpu = self.gpu.read().map(|m| m.free);
        let policy = self.policy.read();
        let available = available.saturating_sub(policy.ram_reserve(host.total_ram_bytes));
        let headroom = if policy.gpu_layers > 0 {
            gpu.map_or(available, |free| {
                free.saturating_sub(policy.vram_reserve()).min(available)
            })
        } else {
            available
        };
        let gib = headroom / (1 << 30);
        let total = host.total_ram_bytes / (1 << 30);
        // The coarse hardware tiers are a ceiling. The current context
        // and pinned weights must also fit under the same limits used on send.
        let fits = |tier| !self.exceeds_reserve(host, tier, false, &policy);
        if gib >= 19 && total >= 48 && fits(Tier3) {
            Tier3
        } else if gib >= 10 && total >= 28 && fits(Tier2Plus) {
            Tier2Plus
        } else if gib >= 5 && total >= 16 && fits(Tier2) {
            Tier2
        } else if gib >= 3 && total >= 8 && fits(Tier1) {
            Tier1
        } else {
            Tier0
        }
    }
}

#[test]
fn leaving_chat_shortens_only_long_idle_timeouts_and_respects_the_setting() {
    let host = Resources::default();
    host.policy.write().chat_idle_secs = 900;
    assert_eq!(host.idle_timeout(false).as_secs(), 900);
    assert_eq!(host.idle_timeout(true).as_secs(), 30);
    host.left_chat();
    assert_eq!(host.idle_timeout(false).as_secs(), 30);
    host.policy.write().release_on_hide = false;
    assert_eq!(host.idle_timeout(false).as_secs(), 900);
    host.policy.write().chat_idle_secs = 0;
    assert_eq!(host.idle_timeout(false).as_secs(), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongphoto_core::{AiTier, ChatTier, HardwareInfo};
    fn host() -> HardwareInfo {
        HardwareInfo {
            total_ram_bytes: 32 << 30,
            cpu_cores: 8,
            recommended_vision_tier: AiTier::Tier2,
            recommended_chat_tier: ChatTier::Tier2,
        }
    }
    #[tokio::test]
    async fn chat_retires_in_flight_and_queued_background_reads() {
        let resources = Resources::default();
        let previous = resources.analysis_epoch.load(Ordering::Acquire);
        let pipeline = Arc::new(AiPipeline::deterministic_test());
        let read = resources.background_read(previous, std::future::pending::<i32>());
        let start = async {
            tokio::task::yield_now().await;
            resources
                .begin(&pipeline, "user".into(), "reply".into(), "thread".into())
                .unwrap()
        };
        let (retired, turn) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(read, start)
        })
        .await
        .unwrap();
        assert!(retired.is_none());
        assert_eq!(
            resources.background_read(previous, async { 42 }).await,
            None
        );
        drop(turn);
        let fresh = resources.analysis_epoch.load(Ordering::Acquire);
        assert_eq!(
            resources.background_read(fresh, async { 42 }).await,
            Some(42)
        );
    }

    #[test]
    fn skipping_image_review_keeps_the_search_and_cannot_interrupt_a_later_turn() {
        let host = Resources::default();
        let pipeline = Arc::new(AiPipeline::deterministic_test());
        let begin = |id: &str| {
            host.begin(&pipeline, "alice".into(), id.into(), "thread".into())
                .unwrap()
        };
        let mut turn = begin("first");
        assert!(!host.skip_review("alice", "first"));
        turn.lease.begin_review();
        assert!(host.reviewing("alice", "first"));
        assert!(!host.reviewing("bob", "first"));
        assert!(!host.skip_review("bob", "first"));
        assert!(!host.skip_review("alice", ""));
        assert!(host.skip_review("alice", "first"));
        assert!(!turn.lease.reviewing());
        assert!(!turn.lease.finish_review());
        assert!(!host.skip_review("alice", "first"));
        assert!(turn.check().is_ok() && host.busy());
        turn.finish();
        drop(turn);

        let next = begin("second");
        next.lease.begin_review();
        assert!(!host.skip_review("alice", "first"));
        assert!(next.lease.finish_review());
        assert!(!host.skip_review("alice", "second"));
        assert!(next.check().is_ok());
        assert!(host.stop(Some(("alice", "second"))));
        assert!(next.check().is_err());
    }

    #[test]
    fn deleting_a_conversation_only_interrupts_its_own_active_request() {
        let host = Resources::default();
        let pipeline = Arc::new(AiPipeline::deterministic_test());
        let turn = host
            .begin(&pipeline, "alice".into(), "request".into(), "thread".into())
            .unwrap();
        assert!(!host.stop_session("bob", "thread"));
        assert!(!host.stop_session("alice", "different"));
        assert!(turn.check().is_ok());
        assert!(host.stop_session("alice", "thread"));
        assert!(turn.check().is_err());
    }

    #[test]
    fn desktop_hide_releases_after_the_last_lease_unless_superseded() {
        let host = Resources::default();
        let pipeline = Arc::new(AiPipeline::deterministic_test());
        let begin = || {
            host.begin(&pipeline, "alice".into(), "request".into(), "thread".into())
                .unwrap()
        };
        let mut turn = begin();
        let worker = turn.lease.clone();
        host.defer_hidden_release();
        host.left_chat();
        assert!(host.take_hidden_release().is_none());
        assert!(turn.check().is_ok());
        turn.finish();
        drop(turn);
        assert!(host.take_hidden_release().is_none());
        drop(worker);
        let configuring = host.config_lock.try_lock().unwrap();
        assert!(host.take_hidden_release().is_none());
        drop(configuring);
        let releasing = host.take_hidden_release().unwrap();
        assert!(host.config_lock.try_lock().is_err());
        drop(releasing);
        assert!(host.take_hidden_release().is_none());

        // A new turn or opting out before the sweep cancels the old hint.
        host.defer_hidden_release();
        let mut next = begin();
        next.finish();
        drop(next);
        assert!(host.take_hidden_release().is_none());
        host.defer_hidden_release();
        host.policy.write().release_on_hide = false;
        assert!(host.take_hidden_release().is_none());
        host.defer_hidden_release();
        host.policy.write().release_on_hide = true;
        assert!(host.take_hidden_release().is_none());

        // Native close and the web view can both observe the same hide.
        host.defer_hidden_release();
        host.defer_hidden_release();
        host.clear_hidden_release();
        assert!(host.take_hidden_release().is_none());
        host.defer_hidden_release();
        host.defer_hidden_release();
        assert!(host.take_hidden_release().is_some());
        assert!(host.take_hidden_release().is_none());
    }

    #[test]
    fn balanced_search_obeys_chat_timeout_without_touching_other_tiers() {
        use std::time::{Duration, Instant};
        let host = Resources::default();
        let recent = Instant::now();
        let earlier = recent - Duration::from_secs(35);
        host.note_text_inference(AiTier::Tier1, earlier);
        host.note_text_inference(AiTier::Tier2, recent);
        assert!(!host.text_release_due(false));
        host.left_chat();
        assert!(host.text_release_due(false));
        assert_eq!(
            host.take_idle_text(host.idle_timeout(false)),
            [(AiTier::Tier1, earlier)]
        );
        assert!(!host.text_release_due(false));
        host.policy.write().mode = Mode::Maximum;
        host.note_text_inference(AiTier::Tier3, earlier);
        assert_eq!(
            host.take_idle_text(Duration::ZERO),
            [(AiTier::Tier2, recent)]
        );
    }

    #[tokio::test]
    async fn release_discards_a_read_started_while_the_model_was_resident() {
        let resources = Resources::default();
        resources.available.store(20 << 30, Ordering::Relaxed);
        resources.policy.write().gpu_layers = 16;
        *resources.gpu.write() = Some(crate::ai::gpu::Memory {
            free: 5 << 30,
            used: 11 << 30,
        });
        let limited = || resources.cold_start_limited(&host(), ChatTier::Tier3, false, false);
        assert!(limited());
        let task = tokio::spawn(async {
            Some(crate::ai::gpu::Memory {
                free: 5 << 30,
                used: 11 << 30,
            })
        });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        *resources.gpu_check.lock().await = GpuCheck {
            started: Some(std::time::Instant::now()),
            pending: Some(task),
        };

        resources.invalidate_gpu_sample();
        assert!(!limited());
        resources.sample_gpu(false, 20).await;
        assert!(resources.gpu.read().is_none());
        let check = resources.gpu_check.lock().await;
        assert!(check.started.is_none());
        assert!(check.pending.is_none());
    }

    #[tokio::test]
    async fn late_driver_results_are_discarded_when_gaming_starts() {
        let host = Resources::default();
        let (finish, wait) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            wait.await.unwrap();
            Some(crate::ai::gpu::Memory { free: 42, used: 8 })
        });
        let id = task.id();
        *host.gpu_check.lock().await = GpuCheck {
            started: Some(std::time::Instant::now()),
            pending: Some(task),
        };
        host.sample_gpu(true, 0).await;
        assert_eq!(
            host.gpu_check.lock().await.pending.as_ref().unwrap().id(),
            id
        );
        host.policy.write().mode = Mode::Gaming;
        host.sample_gpu(false, 0).await;
        finish.send(()).unwrap();
        while !host
            .gpu_check
            .lock()
            .await
            .pending
            .as_ref()
            .unwrap()
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        host.policy.write().mode = Mode::Balanced;
        host.sample_gpu(false, 0).await;
        assert!(host.gpu_check.lock().await.pending.is_none());
        assert!(host.gpu.read().is_none());
    }

    #[tokio::test]
    async fn accepted_configuration_owns_the_slot_after_a_disconnect() {
        let host = Arc::new(Resources::default());
        let first = host.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        let applied = Arc::new(AtomicBool::new(false));
        let saved = applied.clone();
        let caller = tokio::spawn(async move {
            first
                .configure(async move {
                    entered.send(()).unwrap();
                    wait.await.unwrap();
                    saved.store(true, Ordering::Release);
                    Ok(())
                })
                .await
        });
        started.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(host.config_lock.try_lock().is_err());
        resume.send(()).unwrap();
        let _next = host.config_lock.lock().await;
        assert!(applied.load(Ordering::Acquire));
    }

    #[test]
    fn recommended_chat_fits_the_pinned_weights_and_selected_context() {
        let r = Resources::default();
        let hardware = host();
        let reserve = r.policy.read().ram_reserve(hardware.total_ram_bytes);
        let check = |gib: u64, expected| {
            r.available.store(reserve + (gib << 30), Ordering::Relaxed);
            assert_eq!(r.suggested_tier(&hardware), expected);
            assert!(!r.cold_start_limited(&hardware, expected, false, false));
        };
        check(3, ChatTier::Tier0);
        assert!(r.cold_start_limited(&hardware, ChatTier::Tier1, false, false));
        check(4, ChatTier::Tier1);
        check(5, ChatTier::Tier1);
        assert!(r.cold_start_limited(&hardware, ChatTier::Tier2, false, false));
        check(6, ChatTier::Tier2);
        r.policy.write().context = 32768;
        check(6, ChatTier::Tier1);
    }

    #[test]
    fn smart_has_room_for_the_observed_cpu_peak_before_dipping_into_the_reserve() {
        let r = Resources::default();
        let host = host();
        let reserve = r.policy.read().ram_reserve(host.total_ram_bytes);
        r.policy.write().gpu_layers = 0;
        for (context, peak_mib) in [(4096, 5326u64), (8192, 5378)] {
            r.policy.write().context = context;
            r.available
                .store(reserve + (peak_mib << 20), Ordering::Relaxed);
            assert!(r.cold_start_limited(&host, ChatTier::Tier2, false, false));
            r.available.store(reserve + (6 << 30), Ordering::Relaxed);
            assert!(!r.cold_start_limited(&host, ChatTier::Tier2, false, false));
        }
    }

    #[test]
    fn admission_accounts_for_partial_offload_and_separate_reserves() {
        let r = Resources::default();
        r.available.store(30 << 30, Ordering::Relaxed);
        let limited = || r.cold_start_limited(&host(), ChatTier::Tier3, false, false);
        *r.gpu.write() = Some(crate::ai::gpu::Memory {
            free: 1 << 30,
            used: 8 << 30,
        });
        r.policy.write().gpu_layers = 4;
        assert!(limited());
        r.policy.write().gpu_layers = 0;
        assert!(!limited());
        r.policy.write().gpu_layers = 12;
        *r.gpu.write() = Some(crate::ai::gpu::Memory {
            free: 12 << 30,
            used: 4 << 30,
        });
        assert!(!limited());
        r.policy.write().vram_reserve_mib = 11 * 1024;
        assert!(limited());
        r.policy.write().vram_reserve_mib = 0;
        r.policy.write().gpu_layers = 99;
        assert!(limited());
        assert_eq!(r.lighter_layers(&host(), ChatTier::Tier3), Some(16));
        assert_eq!(r.policy.read().gpu_layers, 99);
        r.available.store(8 << 30, Ordering::Relaxed);
        assert_eq!(r.lighter_layers(&host(), ChatTier::Tier3), None);
        r.available.store(30 << 30, Ordering::Relaxed);
        assert!(!r.cold_start_limited(&host(), ChatTier::Tier3, false, true));
        r.policy.write().gpu_layers = 0;
        r.policy.write().ram_reserve_mib = 24 * 1024;
        assert!(limited());
        assert!(!r.cold_start_limited(&host(), ChatTier::Tier0, false, false));
    }
    #[test]
    fn visual_admission_reserves_the_same_buffers_before_and_after_routing() {
        let r = Resources::default();
        let host = host();
        let tier = ChatTier::Tier2Plus;
        let spec = truongphoto_ai::find_model_spec(tier.chat_model_id().unwrap()).unwrap();
        let weights = spec.files[0].approx_bytes;
        let reserve = r.policy.read().ram_reserve(host.total_ram_bytes);
        r.policy.write().gpu_layers = 0;
        r.policy.write().context = 4096;
        let text = weights + chat_buffers(true, 4096, None);
        let visual = weights + chat_buffers(true, 16384, Some(spec.files[1].approx_bytes));
        // Both include a margin over startup and generation on a 16 GiB
        // CPU-only Windows runner, using the packaged 12B model.
        assert!(text > (7400 << 20));
        assert!(visual > (8600 << 20));
        for (free, limited) in [(visual - 1, true), (visual, false)] {
            r.available.store(free + reserve, Ordering::Relaxed);
            assert!(!r.cold_start_limited(&host, tier, false, false));
            assert_eq!(r.visual_limited(&host, tier, false), limited);
            r.available.store(free + reserve - text, Ordering::Relaxed);
            assert_eq!(r.visual_limited(&host, tier, true), limited);
        }
        for disabled in [None, Some("0"), Some("false"), Some("OFF")] {
            assert_eq!(repack_budget(weights, disabled), 0);
        }
        assert_eq!(repack_budget(weights, Some("1")), weights);
    }

    #[test]
    fn a_resident_text_model_does_not_guarantee_room_for_visual_reranking() {
        let host = host();
        let r = Resources::default();
        r.available.store(20 << 30, Ordering::Relaxed);
        let set_free = |free| {
            *r.gpu.write() = Some(crate::ai::gpu::Memory {
                free,
                used: (16 << 30) - free,
            });
        };
        set_free(13 << 30);
        assert!(!r.visual_limited(&host, ChatTier::Tier3, true));
        r.invalidate_gpu_sample();
        set_free(2 << 30);
        assert!(!r.cold_start_limited(&host, ChatTier::Tier3, false, true));
        assert!(r.visual_limited(&host, ChatTier::Tier3, true));
        r.policy.write().gpu_layers = 0;
        assert!(!r.visual_limited(&host, ChatTier::Tier3, true));
    }

    #[test]
    fn cold_visual_pass_budgets_weights_after_an_idle_unload() {
        let r = Resources::default();
        r.available.store(10 << 30, Ordering::Relaxed);
        assert!(r.visual_limited(&host(), ChatTier::Tier3, false));
        assert!(!r.visual_limited(&host(), ChatTier::Tier3, true));
        r.pressure.store(true, Ordering::Relaxed);
        assert!(r.visual_limited(&host(), ChatTier::Tier3, true));
    }

    #[test]
    fn old_policy_loads_new_defaults_without_changing_existing_user_choices() {
        let mut p: Policy =
            serde_json::from_value(serde_json::json!({"auto_merge":true,"cpu_threads":6})).unwrap();
        assert!(p.valid() && p.auto_merge && !p.auto_gaming && p.auto_resume);
        assert_eq!(p.sensitivity, Sensitivity::Conservative);
        assert!(!Policy::default().auto_merge);
        p.game_apps.push("example.exe".into());
        assert!(p.valid());
        p.game_apps.push("C:/games/other.exe".into());
        assert!(!p.valid());
    }
}
