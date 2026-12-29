use crate::ai::AiCoordinator;
use crate::ingest::{
    cache_mgr::CacheManager, scanner::ScanCoordinator, watcher::FolderWatcherManager,
};
use crate::mdns::MdnsHandle;
use crate::rate_limit::AuthRateLimiter;
use crate::tailscale::{SystemTailscaleRunner, TailscaleManager, TailscaleRunner};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use std::time::Instant;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use truongphoto_ai::AiPipeline;
use truongphoto_core::{
    HardwareInfo, PowerState, ServerConfig, StoragePaths, ThrottleStatus, WsServerEvent,
};
use truongphoto_db::DbHandle;

/// Resource use reported in the server status heartbeat.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessUsage {
    pub ram_bytes: u64,
    pub chat_bytes: u64,
    pub chat_cpu_percent: f32,
    pub cpu_percent: f32,
    pub system_cpu_percent: f32,
}

/// Shared application state injected into every Axum route and extractor.
pub struct AppState {
    pub db: DbHandle,
    pub(crate) exports: Mutex<crate::routes::export::ExportJobs>,
    /// Upload requests being received right now (an automatic update waits for them).
    pub uploads_in_flight: std::sync::atomic::AtomicUsize,
    /// Shared by user-initiated and scheduled purges. Held through disk
    /// moves and database finalization, even if the caller disconnects.
    pub(crate) trash_lock: Arc<tokio::sync::Mutex<()>>,
    pub config: ServerConfig,
    pub default_paths: StoragePaths,
    pub started_at: Instant,
    pub rate_limiter: AuthRateLimiter,
    pub gate_key: RwLock<[u8; 32]>,
    pub desktop_secret: Option<String>,
    pub ws_tx: broadcast::Sender<WsServerEvent>,
    pub power_rx: watch::Receiver<PowerState>,
    pub throttle_tx: watch::Sender<ThrottleStatus>,
    pub throttle_rx: watch::Receiver<ThrottleStatus>,
    pub mdns: Mutex<MdnsHandle>,
    pub hardware: HardwareInfo,
    pub bound_port: u16,
    pub shutdown_token: CancellationToken,
    pub cache_mgr: Arc<CacheManager>,
    pub scanner: Arc<ScanCoordinator>,
    pub watcher: Arc<FolderWatcherManager>,
    pub ai: Arc<AiCoordinator>,
    pub resources: crate::ai::resources::Resources,
    pub tailscale: Arc<TailscaleManager>,
    sys: Mutex<System>,
    pid: Pid,
}

impl AppState {
    /// Operations which can outlive the requesting window and don't appear
    /// in the import/export queue. Idle models and cached replies are safe.
    pub fn restart_blocker(&self) -> Option<&'static str> {
        if self
            .uploads_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            return Some("Photos are uploading");
        }
        if self.exports.lock().busy() {
            return Some("Photos are being exported");
        }
        if self.trash_lock.try_lock().is_err() {
            return Some("Trash cleanup is in progress");
        }
        if self.resources.backup_lock.try_lock().is_err() {
            return Some("A library backup is running");
        }
        if self.resources.busy() {
            return Some("Ask AI is answering a question");
        }
        if self.ai.downloads.in_progress() {
            return Some("An AI model is downloading");
        }
        if self.resources.health_lock.try_lock().is_err() {
            return Some("A library health check or repair is in progress");
        }
        if self.resources.config_lock.try_lock().is_err() {
            return Some("AI settings are being applied");
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: DbHandle,
        config: ServerConfig,
        gate_key: [u8; 32],
        ws_tx: broadcast::Sender<WsServerEvent>,
        power_rx: watch::Receiver<PowerState>,
        mdns: MdnsHandle,
        hardware: HardwareInfo,
        bound_port: u16,
        shutdown_token: CancellationToken,
    ) -> Self {
        Self::try_new(
            db,
            config,
            gate_key,
            ws_tx,
            power_rx,
            mdns,
            hardware,
            bound_port,
            shutdown_token,
        )
        .expect("initialize test server state")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        db: DbHandle,
        config: ServerConfig,
        gate_key: [u8; 32],
        ws_tx: broadcast::Sender<WsServerEvent>,
        power_rx: watch::Receiver<PowerState>,
        mdns: MdnsHandle,
        hardware: HardwareInfo,
        bound_port: u16,
        shutdown_token: CancellationToken,
    ) -> Result<Self, truongphoto_ai::AiError> {
        let default_paths = StoragePaths::from_data_dir(config.data_dir.clone());
        let desktop_secret = config.desktop_bootstrap_token.clone();
        let pid = Pid::from_u32(std::process::id());
        let sys = System::new();
        let cache_mgr = Arc::new(CacheManager::new(db.clone()));
        let scanner = Arc::new(ScanCoordinator::new());
        let watcher = Arc::new(FolderWatcherManager::new());
        let ai = Arc::new(AiCoordinator::production(&default_paths)?);
        let tailscale = Arc::new(TailscaleManager::new(Arc::new(SystemTailscaleRunner)));
        let (throttle_tx, throttle_rx) = watch::channel(ThrottleStatus::default());

        Ok(Self {
            db,
            trash_lock: Arc::default(),
            exports: Mutex::default(),
            uploads_in_flight: std::sync::atomic::AtomicUsize::new(0),
            config,
            default_paths,
            started_at: Instant::now(),
            rate_limiter: AuthRateLimiter::new(),
            gate_key: RwLock::new(gate_key),
            desktop_secret,
            ws_tx,
            power_rx,
            throttle_tx,
            throttle_rx,
            mdns: Mutex::new(mdns),
            hardware,
            bound_port,
            shutdown_token,
            cache_mgr,
            scanner,
            watcher,
            ai,
            resources: Default::default(),
            tailscale,
            sys: Mutex::new(sys),
            pid,
        })
    }

    /// Returns a snapshot of the current process HMAC key used to sign `tp_gate` cookies.
    pub fn gate_key_snapshot(&self) -> [u8; 32] {
        *self.gate_key.read()
    }

    /// Rotates the `tp_gate` HMAC key, immediately invalidating all outstanding server-PIN gate cookies.
    pub fn rotate_gate_key(&self, next_key: [u8; 32]) {
        *self.gate_key.write() = next_key;
    }

    /// Replaces the AI pipeline (e.g. injecting `AiPipeline::deterministic_test()` for offline tests).
    pub fn with_ai_pipeline(mut self, pipeline: AiPipeline) -> Self {
        let vectors_dir = self.default_paths.vectors_dir.clone();
        let models_dir = self.default_paths.models_dir.clone();
        self.ai = Arc::new(AiCoordinator::new(
            vectors_dir,
            models_dir,
            Arc::new(pipeline),
        ));
        self
    }

    /// Replaces the Tailscale CLI runner (e.g. injecting a mock `TailscaleRunner` in tests).
    pub fn with_tailscale_runner(mut self, runner: Arc<dyn TailscaleRunner>) -> Self {
        self.tailscale = Arc::new(TailscaleManager::new(runner));
        self
    }

    /// This process's resident memory (bytes) and CPU use (percent of the whole computer), and
    /// the whole computer's CPU use. CPU figures cover the time since the previous call.
    pub fn process_usage(&self) -> ProcessUsage {
        let pid = self.ai.pipeline().chat.runtime_info().pid;
        let mut cached = self.resources.usage.lock();
        if let Some((when, prev, usage)) = *cached {
            if pid == prev && when.elapsed() < std::time::Duration::from_secs(2) {
                return usage;
            }
        }
        let mut sys = self.sys.lock();
        let chat_pid = pid.map(Pid::from_u32);
        let mut pids = vec![self.pid];
        pids.extend(chat_pid);
        // Include the previous child in the refresh once so sysinfo drops
        // its per-process state after the chat process has exited.
        if let Some((_, Some(previous), _)) = *cached {
            if Some(previous) != pid {
                pids.push(Pid::from_u32(previous));
            }
        }
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing().with_memory().with_cpu(),
        );
        sys.refresh_cpu_usage();
        let cores = sys.cpus().len().max(1) as f32;
        let (ram_bytes, cpu) = sys
            .process(self.pid)
            .map(|p| (p.memory(), p.cpu_usage() / cores))
            .unwrap_or((0, 0.0));
        let clamp = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 100.0)
            } else {
                0.0
            }
        };
        let child = chat_pid.and_then(|pid| sys.process(pid));
        let chat_bytes = child.map_or(0, |p| p.memory());
        let usage = ProcessUsage {
            chat_bytes,
            chat_cpu_percent: clamp(child.map_or(0., |p| p.cpu_usage() / cores)),
            ram_bytes: ram_bytes.saturating_add(chat_bytes),
            cpu_percent: clamp(cpu + child.map_or(0.0, |p| p.cpu_usage() / cores)),
            system_cpu_percent: clamp(sys.global_cpu_usage()),
        };
        *cached = Some((Instant::now(), pid, usage));
        usage
    }
}
