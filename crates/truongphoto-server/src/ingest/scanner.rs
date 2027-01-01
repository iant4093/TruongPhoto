use crate::error::AppError;
use crate::state::AppState;
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use truongphoto_core::fingerprint::scan_content;
use truongphoto_core::{FolderRecord, JobStatus, PowerState, WsServerEvent};
use truongphoto_db::repo::ingest::ContentMatch;
use truongphoto_db::{repo, rusqlite::params};
use truongphoto_media::{
    classify::{
        classify_path, is_ignored_entry, mime_for_extension, normalized_extension, MediaCategory,
    },
    decode::generate_thumb_and_histogram,
    metadata::extract_metadata,
    volume::resolve_volume_identity,
};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
struct CandidateFile {
    abs_path: PathBuf,
    rel_path: String,
    file_size: u64,
    mtime_ms: i64,
}

/// Coordinates incremental folder scans with per-folder concurrency guards and power-aware throttling.
pub struct ScanCoordinator {
    folder_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    // Keep the check and insertion together across the asynchronous job
    // write. This gate never waits for a scan or a disk walk.
    enqueuing: tokio::sync::Mutex<()>,
    /// Scans queued but not started yet, by folder: one waiting scan already covers any later
    /// change, so bursts of file events don't pile up full rescans.
    waiting: Mutex<HashMap<String, i64>>,
    /// One folder scan at a time: scans are disk-bound, and several at once (all folders at
    /// startup, or "Scan all") would only make each other slower.
    one_at_a_time: Arc<tokio::sync::Semaphore>,
    /// Stops a folder's running and queued scans when the folder is removed from the library.
    cancels: Mutex<HashMap<String, CancellationToken>>,
}

impl Default for ScanCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanCoordinator {
    pub fn new() -> Self {
        Self {
            folder_locks: Mutex::new(HashMap::new()),
            enqueuing: tokio::sync::Mutex::new(()),
            waiting: Mutex::new(HashMap::new()),
            one_at_a_time: Arc::new(tokio::sync::Semaphore::new(1)),
            cancels: Mutex::new(HashMap::new()),
        }
    }

    /// The token that stops `folder_id`'s scans (a new one once the last was used).
    fn cancel_token(&self, folder_id: &str) -> CancellationToken {
        let mut map = self.cancels.lock();
        let token = map.entry(folder_id.to_string()).or_default();
        if token.is_cancelled() {
            *token = CancellationToken::new();
        }
        token.clone()
    }

    /// Stops `folder_id`'s running scan at the next file and drops its queued ones (their jobs
    /// end as cancelled), so removing the folder doesn't wait for a whole scan.
    pub(crate) fn cancel_folder_scans(&self, folder_id: &str) {
        if let Some(token) = self.cancels.lock().remove(folder_id) {
            token.cancel();
        }
    }

    pub(crate) fn folder_lock(&self, folder_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.folder_locks.lock();
        map.entry(folder_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// The scan turn, taken only when no folder scan is running or queued: held, it keeps any
    /// scan from starting until it is dropped.
    fn try_idle_turn(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        if !self.waiting.lock().is_empty() {
            return None;
        }
        self.one_at_a_time.try_acquire().ok()
    }

    /// Creates a `folder_scan` job row immediately and spawns a background scan task.
    pub async fn enqueue_folder_scan(
        &self,
        state: &Arc<AppState>,
        folder_id: String,
    ) -> Result<i64, AppError> {
        let fid_check = folder_id.clone();
        let exists = state
            .db
            .read(move |conn| repo::folders::get_folder_by_id(conn, &fid_check))
            .await?;
        if exists.is_none() {
            return Err(AppError::not_found("Watched folder not found."));
        }
        let _enqueue = self.enqueuing.lock().await;
        if let Some(job_id) = self.waiting.lock().get(&folder_id) {
            return Ok(*job_id);
        }

        let payload_json = json!({ "folder_id": folder_id }).to_string();
        let now_ms = Utc::now().timestamp_millis();
        let job = state
            .db
            .write(move |conn| {
                repo::jobs::enqueue_job(
                    conn,
                    &repo::jobs::EnqueueJob {
                        kind: "folder_scan".to_string(),
                        payload_json,
                        priority: 10,
                        max_attempts: 1,
                        run_after_ms: now_ms,
                    },
                )
            })
            .await?;

        let job_id = job.id;
        let lock = self.folder_lock(&folder_id);
        let cancel = self.cancel_token(&folder_id);
        let state_cloned = state.clone();
        self.waiting.lock().insert(folder_id.clone(), job_id);

        let one_at_a_time = Arc::clone(&self.one_at_a_time);
        tokio::spawn(async move {
            // A folder removed while this scan waits ends it here, without waiting for its turn.
            let turn = tokio::select! {
                guard = lock.lock() => {
                    tokio::select! {
                        turn = one_at_a_time.acquire_owned() => Some((guard, turn)),
                        _ = cancel.cancelled() => None,
                    }
                }
                _ = cancel.cancelled() => None,
            };
            {
                let mut waiting = state_cloned.scanner.waiting.lock();
                if waiting.get(&folder_id) == Some(&job_id) {
                    waiting.remove(&folder_id);
                }
            }
            let Some((_guard, _turn)) = turn else {
                let _ = mark_job_cancelled(&state_cloned, job_id).await;
                return;
            };
            if state_cloned.shutdown_token.is_cancelled() || cancel.is_cancelled() {
                let _ = mark_job_cancelled(&state_cloned, job_id).await;
                return;
            }

            if let Err(err) = mark_job_running(&state_cloned, job_id).await {
                tracing::error!(job_id, error = %err, "failed to mark folder_scan job running");
                return;
            }

            match run_folder_scan(&state_cloned, &folder_id, job_id, &cancel).await {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!(job_id, folder_id = %folder_id, error = %err, "folder scan aborted/failed");
                    let now_ms = Utc::now().timestamp_millis();
                    let msg = err.to_string();
                    let _ = state_cloned
                        .db
                        .write(move |conn| repo::jobs::fail_job(conn, job_id, &msg, None, now_ms))
                        .await;
                    let _ = state_cloned.ws_tx.send(WsServerEvent::JobProgress {
                        job_id,
                        kind: "folder_scan".to_string(),
                        status: JobStatus::Failed,
                        processed: 0,
                        total: None,
                        message: Some(err.to_string()),
                    });
                }
            }
        });

        Ok(job_id)
    }
}

async fn mark_job_running(state: &AppState, job_id: i64) -> anyhow::Result<()> {
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE jobs
                 SET status = 'running',
                     attempts = attempts + 1,
                     started_at_ms = COALESCE(started_at_ms, ?2),
                     updated_at_ms = ?2
                 WHERE id = ?1",
                params![job_id, now_ms],
            )?;
            Ok(())
        })
        .await?;
    Ok(())
}

async fn mark_job_cancelled(state: &AppState, job_id: i64) -> anyhow::Result<()> {
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE jobs
                 SET status = 'cancelled',
                     finished_at_ms = ?2,
                     updated_at_ms = ?2
                 WHERE id = ?1",
                params![job_id, now_ms],
            )?;
            Ok(())
        })
        .await?;
    Ok(())
}

/// How often folders marked offline are checked for their drive coming back.
const OFFLINE_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Brings offline folders back by themselves: every minute, any folder whose drive is back (the
/// folder exists and its volume matches) is marked online, watched again and rescanned, so
/// photos work again without anyone pressing "Check & Scan".
///
/// Shortly after startup every folder is checked once: a drive missing at launch is marked
/// offline (so it comes back by itself later), and online folders are rescanned to pick up
/// changes made while the app was closed.
pub fn spawn_offline_folder_recheck(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::select! {
            _ = state.shutdown_token.cancelled() => return,
            // Late enough for network drives that connect a little after sign-in.
            _ = tokio::time::sleep(std::time::Duration::from_secs(90)) => {}
        }
        if let Ok(folders) = state
            .db
            .read(|conn| {
                let views =
                    repo::folders::list_folders(conn, &truongphoto_core::RbacScope::AdminAll)?;
                let mut records = Vec::new();
                for view in views.into_iter().filter(|f| !f.is_offline) {
                    if let Some(record) = repo::folders::get_folder_by_id(conn, &view.id)? {
                        records.push(record);
                    }
                }
                Ok(records)
            })
            .await
        {
            for folder in folders {
                if state.shutdown_token.is_cancelled() {
                    return;
                }
                if matches!(verify_volume_online(&state, &folder).await, Ok(true)) {
                    let _ = state
                        .scanner
                        .enqueue_folder_scan(&state, folder.id.clone())
                        .await;
                }
            }
        }
        loop {
            tokio::select! {
                _ = state.shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(OFFLINE_RECHECK_INTERVAL) => {}
            }
            let Ok(offline) = state
                .db
                .read(|conn| {
                    let views =
                        repo::folders::list_folders(conn, &truongphoto_core::RbacScope::AdminAll)?;
                    let mut records = Vec::new();
                    for view in views.into_iter().filter(|f| f.is_offline) {
                        if let Some(record) = repo::folders::get_folder_by_id(conn, &view.id)? {
                            records.push(record);
                        }
                    }
                    Ok(records)
                })
                .await
            else {
                continue;
            };
            for folder in offline {
                if matches!(verify_volume_online(&state, &folder).await, Ok(true)) {
                    tracing::info!(folder = %folder.root_path, "library folder is back online");
                    let _ = state
                        .scanner
                        .enqueue_folder_scan(&state, folder.id.clone())
                        .await;
                }
            }
        }
    })
}

/// Checks if a watched folder directory and volume UUID are online; updates DB and broadcasts events on transitions.
pub(crate) async fn verify_volume_online(
    state: &Arc<AppState>,
    folder: &FolderRecord,
) -> anyhow::Result<bool> {
    let root_path = PathBuf::from(&folder.root_path);
    let expected_uuid = folder.volume_uuid.clone();

    let (is_dir, current_vol) = tokio::task::spawn_blocking(move || {
        let dir_ok = root_path.is_dir();
        let vol = if dir_ok {
            resolve_volume_identity(&root_path)
        } else {
            Default::default()
        };
        (dir_ok, vol)
    })
    .await?;

    let uuid_mismatch = match expected_uuid.as_deref() {
        Some(expected) => current_vol.volume_uuid.as_deref() != Some(expected),
        None => false,
    };

    if !is_dir || uuid_mismatch {
        if folder.is_offline {
            // Already known to be offline (the periodic recheck): nothing to tell anyone.
            return Ok(false);
        }
        let fid = folder.id.clone();
        let now_ms = Utc::now().timestamp_millis();
        state.watcher.unwatch_folder(&folder.id);
        state
            .db
            .write(move |conn| repo::folders::set_folder_offline(conn, &fid, true, now_ms))
            .await?;
        let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
            folder_id: folder.id.clone(),
            action: "offline".to_string(),
        });
        return Ok(false);
    }

    if folder.is_offline {
        let fid = folder.id.clone();
        let now_ms = Utc::now().timestamp_millis();
        state
            .db
            .write(move |conn| repo::folders::set_folder_offline(conn, &fid, false, now_ms))
            .await?;
        // Photos on this drive skipped while it was offline can get their Smart Search embedding now.
        *state.ai.vision_requeue.lock() = crate::ai::coordinator::VisionRequeue::Due;
        state.ai.notify_work();
        state
            .watcher
            .ensure_watched(state, folder.id.clone(), PathBuf::from(&folder.root_path))
            .await;
        let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
            folder_id: folder.id.clone(),
            action: "online".to_string(),
        });
    }

    Ok(true)
}

/// Blocks a folder scan while the computer sleeps. Battery power does not pause scans (it only
/// drops them to one worker): a scan stopped halfway would leave the library half updated, with
/// moved files already marked missing. The battery pause applies to AI work only.
async fn wait_while_sleeping_or_cancelled(state: &AppState) -> bool {
    let mut power_rx = state.power_rx.clone();
    let mut throttle_rx = state.throttle_rx.clone();
    loop {
        if state.shutdown_token.is_cancelled() {
            return false;
        }
        let sleeping = power_rx.borrow().sleeping;
        let throttle = throttle_rx.borrow().clone();
        let paused_by_throttle = throttle.active && throttle.reason.as_deref() == Some("sleep");

        if sleeping || paused_by_throttle {
            tokio::select! {
                _ = state.shutdown_token.cancelled() => return false,
                res = power_rx.changed() => {
                    if res.is_err() {
                        return !state.shutdown_token.is_cancelled();
                    }
                }
                res = throttle_rx.changed() => {
                    if res.is_err() {
                        return !state.shutdown_token.is_cancelled();
                    }
                }
            }
            continue;
        }

        if is_busy_throttle(&throttle) {
            tokio::select! {
                _ = state.shutdown_token.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }

        return !state.shutdown_token.is_cancelled();
    }
}

/// The computer is busy (high CPU, or a full-screen game or video): scan one file at a time.
fn is_busy_throttle(throttle: &truongphoto_core::ThrottleStatus) -> bool {
    throttle.active
        && matches!(
            throttle.reason.as_deref(),
            Some("high_cpu") | Some("fullscreen")
        )
}

fn target_worker_concurrency(state: &AppState, power: PowerState) -> usize {
    let throttle = state.throttle_rx.borrow().clone();
    if state.resources.constrained()
        || power.on_battery
        || (throttle.active && throttle.reason.as_deref() == Some("high_cpu"))
    {
        1
    } else {
        state.hardware.cpu_cores.clamp(1, 4)
    }
}

async fn run_folder_scan(
    state: &Arc<AppState>,
    folder_id: &str,
    job_id: i64,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let fid = folder_id.to_string();
    let default_paths = state.default_paths.clone();
    let (folder_opt, settings) = state
        .db
        .read(move |conn| {
            let f = repo::folders::get_folder_by_id(conn, &fid)?;
            let s = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((f, s))
        })
        .await?;

    let Some(folder) = folder_opt else {
        anyhow::bail!("Watched folder {folder_id} no longer exists");
    };

    if !verify_volume_online(state, &folder).await? {
        anyhow::bail!("Watched folder volume is offline or mismatched");
    }

    // Retry a registration that failed at launch (for example, a share
    // that only just became available). Already watched folders are a no-op.
    state
        .watcher
        .ensure_watched(state, folder.id.clone(), PathBuf::from(&folder.root_path))
        .await;

    let fid = folder.id.clone();
    let existing_index = state
        .db
        .read(move |conn| repo::ingest::list_folder_file_index(conn, &fid))
        .await?;

    let root_path = PathBuf::from(&folder.root_path);
    let skip_dirs = app_owned_dirs_inside(state, &root_path).await?;
    // Consume the map on the blocking worker. The import phase needs
    // just the changed files and the ids left over after a complete walk.
    let walk_cancel = cancel.clone();
    let walk_shutdown = state.shutdown_token.clone();
    let FolderWalk {
        candidates,
        missing_ids,
        saw_file,
        present,
        walk_had_errors,
    } = tokio::task::spawn_blocking(move || {
        let _background = truongphoto_core::process::background_priority();
        let stop = || walk_cancel.is_cancelled() || walk_shutdown.is_cancelled();
        walk_folder_candidates(&root_path, existing_index, &skip_dirs, &stop)
    })
    .await?;
    // Removing the folder (or quitting) stops a long walk of a slow drive part way.
    if state.shutdown_token.is_cancelled() || cancel.is_cancelled() {
        let _ = mark_job_cancelled(state, job_id).await;
        return Ok(());
    }

    // Whether this scan changed anything; an unchanged rescan stays quiet so open apps and phones
    // don't reload the whole library for nothing.
    let mut library_changed = false;
    // When this scan marked files missing: its own purge at the end keeps those (a file moved
    // into a folder whose scan is still queued is relinked there), and the guarded purge
    // scheduled at the end removes them once no scan is running or queued.
    let mut marked_missing_at: Option<i64> = None;
    // Pass 1: mark disappeared paths missing ONLY if root walk had zero I/O errors.
    if !walk_had_errors {
        // A drive with no volume id (network shares, some external drives) can't be told apart
        // from an empty folder left at the same path after an unclean unmount. If a scan of such
        // a folder sees *nothing at all* where there used to be photos, don't treat them as
        // deleted: that would drop favourites, albums and faces. (Moves and partial deletions
        // still go through normally: files are seen elsewhere in the folder then.)
        let suspicious_mass_loss = folder.volume_uuid.is_none() && present > 20 && !saw_file;
        if suspicious_mass_loss {
            tracing::warn!(
                folder = %folder.root_path,
                missing = missing_ids.len(),
                present,
                "most of a folder without a volume id disappeared; not marking files missing"
            );
        }
        if !missing_ids.is_empty() && !suspicious_mass_loss {
            library_changed = true;
            let now_ms = Utc::now().timestamp_millis();
            marked_missing_at = Some(now_ms);
            state
                .db
                .write(move |conn| repo::ingest::mark_files_missing(conn, &missing_ids, now_ms))
                .await?;
        }
    }

    let total = candidates.len() as u64;
    let _ = state.ws_tx.send(WsServerEvent::JobProgress {
        job_id,
        kind: "folder_scan".to_string(),
        status: JobStatus::Running,
        processed: 0,
        total: Some(total),
        message: None,
    });

    // Pass 2: bounded concurrency ingest with battery/sleep/shutdown awareness.
    let thumbs_dir = PathBuf::from(&settings.thumbnails_dir);
    let mut processed = 0u64;
    let mut last_progress_at = Instant::now();
    let mut iter = candidates.into_iter().peekable();
    let mut active: JoinSet<anyhow::Result<bool>> = JoinSet::new();
    // Failures are summed up in one line (a drive unplugged mid-scan fails every file).
    let mut failed_files = 0u64;
    let mut first_failure: Option<String> = None;

    loop {
        if state.shutdown_token.is_cancelled() || cancel.is_cancelled() {
            active.abort_all();
            let _ = mark_job_cancelled(state, job_id).await;
            return Ok(());
        }

        if !wait_while_sleeping_or_cancelled(state).await {
            active.abort_all();
            let _ = mark_job_cancelled(state, job_id).await;
            return Ok(());
        }

        let limit = target_worker_concurrency(state, *state.power_rx.borrow());
        while active.len() < limit && iter.peek().is_some() {
            if let Some(cand) = iter.next() {
                let st = state.clone();
                let fld = folder.clone();
                let tdir = thumbs_dir.clone();
                active.spawn(async move {
                    let item =
                        process_candidate_file(&st, &fld, &tdir, cand, IngestOrigin::Scan).await?;
                    Ok(item.is_some_and(|file| file.changed))
                });
            }
        }

        if active.is_empty() {
            break;
        }

        tokio::select! {
            _ = state.shutdown_token.cancelled() => {
                active.abort_all();
                let _ = mark_job_cancelled(state, job_id).await;
                return Ok(());
            }
            _ = cancel.cancelled() => {
                active.abort_all();
                let _ = mark_job_cancelled(state, job_id).await;
                return Ok(());
            }
            res = active.join_next() => {
                if let Some(join_res) = res {
                    match join_res {
                        Ok(Ok(updated)) => library_changed |= updated,
                        Ok(Err(err)) => {
                            failed_files += 1;
                            if first_failure.is_none() {
                                first_failure = Some(err.to_string());
                            }
                        }
                        Err(join_err) => {
                            failed_files += 1;
                            first_failure.get_or_insert_with(||join_err.to_string());
                            tracing::warn!(folder_id = %folder.id, error = %join_err, "ingest worker panicked");
                        }
                    }
                    processed += 1;
                    if processed.is_multiple_of(25) || last_progress_at.elapsed() >= Duration::from_millis(500) {
                        last_progress_at = Instant::now();
                        let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                            job_id,
                            kind: "folder_scan".to_string(),
                            status: JobStatus::Running,
                            processed,
                            total: Some(total),
                            message: None,
                        });
                    }
                }
            }
        }
    }

    if let Some(first) = first_failure {
        tracing::warn!(
            folder_id = %folder.id,
            failed = failed_files,
            first_error = %first,
            "some media files could not be imported during the scan"
        );
    }

    // Pass 3: re-verify volume online before cleaning up missing files.
    if !verify_volume_online(state, &folder).await? {
        anyhow::bail!("Watched folder volume went offline during scan");
    }

    let now_ms = Utc::now().timestamp_millis();
    let mut purge_cutoff = now_ms.saturating_sub(MISSING_FILE_GRACE_MS);
    if let Some(marked_at) = marked_missing_at {
        purge_cutoff = purge_cutoff.min(marked_at - 1);
    }
    library_changed |= purge_missing_files(state, &folder.id, purge_cutoff).await?;
    let fid_done = folder.id.clone();
    state
        .db
        .write(move |conn| {
            repo::folders::set_folder_last_scanned(conn, &fid_done, now_ms)?;
            repo::jobs::complete_job(conn, job_id, now_ms)?;
            Ok(())
        })
        .await?;

    let _ = state.ws_tx.send(WsServerEvent::JobProgress {
        job_id,
        kind: "folder_scan".to_string(),
        status: JobStatus::Completed,
        processed,
        total: Some(total),
        message: None,
    });
    if marked_missing_at.is_some() {
        schedule_missing_purge(state, folder.id.clone());
    }
    if library_changed {
        let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
            folder_id: folder.id,
            action: "scanned".to_string(),
        });
    }
    state.ai.notify_work();

    Ok(())
}

/// How long a file stays recorded as missing before its photo is removed from the library. A
/// photo moved into another library folder is relinked by that folder's watcher or scan within
/// this time, keeping its favourite, albums and faces.
pub(crate) const MISSING_FILE_GRACE_MS: i64 = 2 * 60 * 1000;
/// After the watcher marks files missing, their folder is purged this long after the last such
/// change (the grace period plus a margin), instead of waiting for the hourly sweep.
const WATCHER_PURGE_DELAY: Duration = Duration::from_millis(MISSING_FILE_GRACE_MS as u64 + 30_000);

/// Folders with a purge scheduled by [`schedule_missing_purge`], and when it is due.
static MISSING_PURGE_DUE: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<String, tokio::time::Instant>>,
> = std::sync::LazyLock::new(Default::default);

/// Removes `folder_id`'s expired missing files [`WATCHER_PURGE_DELAY`] after the latest call for
/// that folder (one waiting task per folder). Skipped when the folder is offline then.
pub(crate) fn schedule_missing_purge(state: &Arc<AppState>, folder_id: String) {
    let due = tokio::time::Instant::now() + WATCHER_PURGE_DELAY;
    if MISSING_PURGE_DUE
        .lock()
        .insert(folder_id.clone(), due)
        .is_some()
    {
        return;
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            let due = {
                let mut pending = MISSING_PURGE_DUE.lock();
                match pending.get(&folder_id) {
                    Some(&due) if due > tokio::time::Instant::now() => due,
                    _ => {
                        pending.remove(&folder_id);
                        break;
                    }
                }
            };
            tokio::select! {
                _ = tokio::time::sleep_until(due) => {}
                _ = state.shutdown_token.cancelled() => {
                    MISSING_PURGE_DUE.lock().remove(&folder_id);
                    return;
                }
            }
        }
        let folder = state
            .db
            .read({
                let fid = folder_id.clone();
                move |conn| repo::folders::get_folder_by_id(conn, &fid)
            })
            .await;
        if let Ok(Some(folder)) = folder {
            let cutoff = Utc::now()
                .timestamp_millis()
                .saturating_sub(MISSING_FILE_GRACE_MS);
            if !purge_folder_if_online(&state, &folder, cutoff).await {
                // A scan is running or queued: check again later.
                schedule_missing_purge(&state, folder_id);
            }
        }
    });
}

/// Removes `folder_id`'s files marked missing at or before `missing_before_ms`, and photos left
/// without any file, with their thumbnails, previews and AI data. Returns whether the library
/// changed, including a pair becoming a single file. Call only while the folder is online.
pub(crate) async fn purge_missing_files(
    state: &Arc<AppState>,
    folder_id: &str,
    missing_before_ms: i64,
) -> anyhow::Result<bool> {
    purge_missing_files_matching(state, folder_id, missing_before_ms, None).await
}

/// [`purge_missing_files`], limited to the file `only_file_id` when given.
async fn purge_missing_files_matching(
    state: &Arc<AppState>,
    folder_id: &str,
    missing_before_ms: i64,
    only_file_id: Option<String>,
) -> anyhow::Result<bool> {
    let fid_cleanup = folder_id.to_string();
    let now_ms = Utc::now().timestamp_millis();
    let default_paths_cleanup = state.default_paths.clone();
    let faces_idx = Arc::clone(state.ai.faces_index());
    let (mut cleanup_artifacts, cleanup_thumbs_dir, cleanup_cache_dir, changes) = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let settings = repo::settings::load_app_settings(&tx, &default_paths_cleanup)?;
            let doomed_assets: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT af.asset_id
                     FROM asset_files af
                     WHERE af.folder_id = ?1
                       AND af.is_missing = 1
                       AND af.updated_at_ms <= ?2
                       AND (?3 IS NULL OR af.id = ?3)
                       AND NOT EXISTS (
                           SELECT 1 FROM asset_files af2
                           WHERE af2.asset_id = af.asset_id
                             AND NOT (af2.folder_id = ?1 AND af2.is_missing = 1
                                      AND af2.updated_at_ms <= ?2
                                      AND (?3 IS NULL OR af2.id = ?3))
                       )",
                )?;
                let rows = stmt
                    .query_map(
                        params![&fid_cleanup, missing_before_ms, only_file_id.as_deref()],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            let artifacts =
                crate::ingest::trash_gc::collect_artifacts_for_assets(&tx, &doomed_assets)?;
            let changes = repo::ingest::cleanup_missing_with_changes(
                &tx,
                &fid_cleanup,
                missing_before_ms,
                only_file_id.as_deref(),
                now_ms,
            )?;
            for pid in &artifacts.affected_people {
                let _ =
                    crate::routes::people::recompute_person_centroid(&tx, &faces_idx, pid, now_ms);
            }
            tx.commit()?;
            Ok((
                artifacts,
                PathBuf::from(settings.thumbnails_dir),
                PathBuf::from(settings.cache_dir),
                changes,
            ))
        })
        .await?;

    cleanup_artifacts
        .thumb_rel_paths
        .extend(changes.obsolete_thumbnails);
    if !changes.obsolete_cache.is_empty() {
        if let Err(error) = state
            .cache_mgr
            .discard_entries(changes.obsolete_cache, &cleanup_cache_dir)
            .await
        {
            tracing::warn!(%error,"could not clean up old paired previews");
        }
    }
    crate::ingest::trash_gc::reap_cleanup_artifacts(
        Arc::clone(&state.ai),
        cleanup_thumbs_dir,
        cleanup_cache_dir,
        cleanup_artifacts,
    )
    .await;
    for asset_id in changes.new_sources {
        state.ai.clear_decode_failure(&asset_id);
    }
    if !changes.refresh.is_empty() {
        schedule_pending_refresh(state, changes.refresh);
    }
    Ok(changes.removed != 0)
}

// The caller already holds a folder lock. Let the refresh take its own
// lock after this scan or watcher pass, then revalidate the pending flag.
fn schedule_pending_refresh(state: &Arc<AppState>, folders: HashMap<String, Vec<String>>) {
    tokio::spawn(refresh_restored_files(Arc::clone(state), folders));
}

/// Hourly: removes photos whose files have been missing longer than the grace period, in online
/// folders only (an unplugged drive's photos are never marked missing, and are kept).
pub(crate) async fn purge_stale_missing_files(state: &Arc<AppState>) {
    let cutoff = Utc::now()
        .timestamp_millis()
        .saturating_sub(MISSING_FILE_GRACE_MS);
    let Ok(folders) = state
        .db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT af.folder_id FROM asset_files af
                 JOIN folders f ON f.id = af.folder_id
                 WHERE af.is_missing = 1 AND af.updated_at_ms <= ?1 AND f.is_offline = 0",
            )?;
            let ids = stmt
                .query_map(params![cutoff], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut records = Vec::new();
            for id in ids {
                if let Some(record) = repo::folders::get_folder_by_id(conn, &id)? {
                    records.push(record);
                }
            }
            Ok(records)
        })
        .await
    else {
        return;
    };
    for folder in folders {
        if state.shutdown_token.is_cancelled() {
            return;
        }
        // Skipped while a scan runs; the scan's own purge or the next sweep catches up.
        let _ = purge_folder_if_online(state, &folder, cutoff).await;
    }
}

/// [`purge_missing_files`] for one folder, only while it is online (an unplugged drive's photos
/// are kept), telling the app when photos were removed. Returns false when skipped because a
/// folder scan is running or queued.
async fn purge_folder_if_online(state: &Arc<AppState>, folder: &FolderRecord, cutoff: i64) -> bool {
    // A scan marks moved and renamed files missing first and relinks them later on (possibly in
    // another folder's scan): purging in between would delete photos that are only moving, with
    // their favourite, albums and faces. So wait until no scan is running or queued, and hold
    // this folder's lock and the scan turn while purging so no scan starts in the middle. The
    // scan's own purge, or a later one, removes what is really gone.
    let lock = state.scanner.folder_lock(&folder.id);
    let Ok(_folder_guard) = lock.try_lock() else {
        return false;
    };
    let Some(_turn) = state.scanner.try_idle_turn() else {
        return false;
    };
    if folder.is_offline || !matches!(verify_volume_online(state, folder).await, Ok(true)) {
        return true;
    }
    match purge_missing_files(state, &folder.id, cutoff).await {
        Ok(true) => {
            let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
                folder_id: folder.id.clone(),
                action: "scanned".to_string(),
            });
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(folder_id = %folder.id, error = %err, "removing missing files failed")
        }
    }
    true
}

/// The app's own folders (data, thumbnails, cache, backups, maps) that sit inside `root`, as
/// paths relative to it. A library folder placed around them (for example a whole drive) must
/// never import the app's thumbnails as photos, which would make more thumbnails, and so on.
pub(crate) async fn app_owned_dirs_inside(
    state: &AppState,
    root: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    // A transient read failure must not make a scan import the app's own
    // thumbnails or a second copy of its managed uploads.
    let default_paths = state.default_paths.clone();
    let dirs = state
        .db
        .read(move |conn| {
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            let mut dirs = vec![default_paths.data_dir];
            dirs.extend(
                repo::folders::managed_upload_roots(conn)?
                    .into_iter()
                    .map(PathBuf::from),
            );
            dirs.extend(
                [
                    settings.thumbnails_dir,
                    settings.cache_dir,
                    settings.backup_dir,
                    settings.map_pmtiles_dir,
                    settings.managed_uploads_dir,
                ]
                .into_iter()
                .map(PathBuf::from),
            );
            Ok(dirs)
        })
        .await?;
    let root = root.to_owned();
    // Comparable paths may resolve symlinks and contact removable drives.
    Ok(tokio::task::spawn_blocking(move || {
        let canon = truongphoto_core::process::comparable_path;
        let root = canon(&root);
        dirs.iter()
            .filter_map(|dir| canon(dir).strip_prefix(&root).ok().map(Path::to_path_buf))
            .filter(|rel| !rel.as_os_str().is_empty())
            .collect()
    })
    .await?)
}

struct FolderWalk {
    candidates: Vec<CandidateFile>,
    missing_ids: Vec<String>,
    saw_file: bool,
    present: usize,
    walk_had_errors: bool,
}

fn include_entry(
    entry: &walkdir::DirEntry,
    existing_index: &HashMap<String, repo::ingest::IndexedFile>,
    root_path: &Path,
    skip_dirs: &[PathBuf],
) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let Some(name) = entry.file_name().to_str() else {
        return false;
    };
    if is_ignored_entry(name) {
        return false;
    }
    // Another app's library: skipped, unless photos from it were already imported
    // (skipping those would mark them missing and drop their albums and faces).
    if entry.file_type().is_dir() && truongphoto_media::classify::is_other_app_library(name) {
        let Some(rel) = compute_rel_path(root_path, entry.path()) else {
            return false;
        };
        let prefix = format!("{rel}/");
        if !existing_index.keys().any(|k| k.starts_with(&prefix)) {
            return false;
        }
    }
    !(entry.file_type().is_dir()
        && !skip_dirs.is_empty()
        && entry
            .path()
            .strip_prefix(root_path)
            .is_ok_and(|rel| skip_dirs.iter().any(|d| d == rel)))
}

fn walk_folder_candidates(
    root_path: &Path,
    mut existing_index: HashMap<String, repo::ingest::IndexedFile>,
    skip_dirs: &[PathBuf],
    stop: &dyn Fn() -> bool,
) -> FolderWalk {
    let mut candidates = Vec::new();
    let mut saw_file = false;
    let present = existing_index
        .values()
        .filter(|entry| !entry.is_missing)
        .count();
    let mut walk_had_errors = false;

    let mut walker = WalkDir::new(root_path).follow_links(false).into_iter();
    // One summary line per walk: an unplugged drive would otherwise log one line per file.
    let mut walk_errors = 0usize;
    let mut first_walk_error: Option<String> = None;
    let mut visited = 0usize;
    while let Some(item) = walker.next() {
        // A partial walk must not mark the rest missing; the caller drops it anyway.
        if visited.is_multiple_of(256) && stop() {
            walk_had_errors = true;
            break;
        }
        visited += 1;
        let entry = match item {
            Ok(e) => e,
            Err(err) => {
                walk_errors += 1;
                if first_walk_error.is_none() {
                    first_walk_error = Some(err.to_string());
                }
                walk_had_errors = true;
                continue;
            }
        };

        if !include_entry(&entry, &existing_index, root_path, skip_dirs) {
            if entry.file_type().is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }

        if classify_path(entry.path()).is_none() {
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                walk_errors += 1;
                if first_walk_error.is_none() {
                    first_walk_error = Some(format!("{}: {err}", entry.path().display()));
                }
                walk_had_errors = true;
                continue;
            }
        };

        let Some(rel_path) = compute_rel_path(root_path, entry.path()) else {
            continue;
        };
        // Seen even when empty: a file caught mid-copy (0 bytes for a moment) must not be
        // treated as deleted, which would drop the photo's favourites, albums and faces.
        saw_file = true;
        let known = existing_index.remove(&rel_path);

        let file_size = meta.len();
        if file_size == 0 {
            continue;
        }

        let mtime_ms = system_time_to_ms(meta.modified().ok());

        if let Some(ex) = known {
            if !ex.is_missing
                && !ex.rescan_required
                && ex.file_size == file_size
                && ex.mtime_ms == mtime_ms
            {
                continue;
            }
        }

        candidates.push(CandidateFile {
            abs_path: entry.path().to_path_buf(),
            rel_path,
            file_size,
            mtime_ms,
        });
    }

    if let Some(first) = first_walk_error {
        tracing::warn!(
            path = %root_path.display(),
            errors = walk_errors,
            first_error = %first,
            "some files or folders could not be read during the scan"
        );
    }

    let missing_ids = if walk_had_errors {
        Vec::new()
    } else {
        existing_index
            .into_values()
            .filter(|entry| !entry.is_missing)
            .map(|entry| entry.file_id)
            .collect()
    };
    FolderWalk {
        candidates,
        missing_ids,
        saw_file,
        present,
        walk_had_errors,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngestOrigin<'a> {
    Scan,
    Upload,
    Watcher,
    Restore,
    /// Explicitly re-read exactly one existing, visible file, even if an
    /// editor preserved the length and modified date while the app was shut.
    Recheck(&'a truongphoto_core::AssetFileView),
}

pub(crate) struct Ingested {
    pub asset_id: String,
    pub changed: bool,
}

impl Ingested {
    fn unchanged(asset_id: String) -> Self {
        Self {
            asset_id,
            changed: false,
        }
    }
    fn changed(asset_id: String) -> Self {
        Self {
            asset_id,
            changed: true,
        }
    }
}

/// Recheck just the originals pending after a restore or a change of display source.
/// Keep the pending flag on a read failure so a later walk can finish the job.
pub(crate) async fn refresh_restored_files(
    state: Arc<AppState>,
    folders: HashMap<String, Vec<String>>,
) {
    for (id, paths) in folders {
        let lock = state.scanner.folder_lock(&id);
        let _guard = tokio::select! {
            _=state.shutdown_token.cancelled()=>return,
            guard=lock.lock()=>guard,
        };
        let Ok(Some(folder)) = state
            .db
            .read(move |conn| repo::folders::get_folder_by_id(conn, &id))
            .await
        else {
            continue;
        };
        if !matches!(verify_volume_online(&state, &folder).await, Ok(true)) {
            continue;
        }
        let root = Path::new(&folder.root_path);
        let mut changed = false;
        for rel in paths {
            if !wait_while_sleeping_or_cancelled(&state).await {
                return;
            }
            let Some(path) = crate::ingest::cache_mgr::safe_join_relative(root, &rel) else {
                continue;
            };
            match ingest_single_file(&state, &folder, &path, IngestOrigin::Restore).await {
                Ok(Some(item)) => changed |= item.changed,
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(folder_id=%folder.id,error=%err,"restored photo refresh deferred")
                }
            }
        }
        if changed {
            state.ai.notify_work();
            let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
                folder_id: folder.id,
                action: "scanned".into(),
            });
        }
    }
}

/// Imports a single upload, a requested refresh or a change reported by the filesystem.
pub(crate) async fn ingest_single_file(
    state: &Arc<AppState>,
    folder: &FolderRecord,
    abs_path: &Path,
    origin: IngestOrigin<'_>,
) -> anyhow::Result<Option<Ingested>> {
    let sym_meta = match tokio::fs::symlink_metadata(abs_path).await {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Ok(None);
    }
    if classify_path(abs_path).is_none() {
        return Ok(None);
    }

    let root_path = Path::new(&folder.root_path);
    // Off the async threads: a sleeping drive can take seconds to answer.
    let inside_root = {
        let (root, file) = (root_path.to_path_buf(), abs_path.to_path_buf());
        tokio::task::spawn_blocking(move || {
            match (std::fs::canonicalize(&root), std::fs::canonicalize(&file)) {
                (Ok(root), Ok(file)) => file.starts_with(root),
                _ => false,
            }
        })
        .await?
    };
    if !inside_root {
        return Ok(None);
    }

    let file_size = sym_meta.len();
    if file_size == 0 {
        return Ok(None);
    }
    let mtime_ms = system_time_to_ms(sym_meta.modified().ok());

    let Some(rel_path) = compute_rel_path(root_path, abs_path) else {
        anyhow::bail!(
            "file {} is outside folder root {}",
            abs_path.display(),
            root_path.display()
        );
    };

    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;
    let thumbs_dir = PathBuf::from(&settings.thumbnails_dir);

    let cand = CandidateFile {
        abs_path: abs_path.to_path_buf(),
        rel_path,
        file_size,
        mtime_ms,
    };

    let final_id = process_candidate_file(state, folder, &thumbs_dir, cand, origin).await?;
    if final_id.as_ref().is_some_and(|result| result.changed) {
        state.ai.notify_work();
    }
    Ok(final_id)
}

/// A file moved from one library folder into another can reach this folder's watcher before the
/// old folder has marked it missing. If a present record with the same fingerprint points at a
/// file that is gone from disk (in a folder whose root is still there), mark it missing now so the
/// new path is relinked to the same photo instead of becoming a duplicate.
async fn claim_moved_away_file(
    state: &Arc<AppState>,
    folder_id: &str,
    partial_blake3: &str,
    file_size: u64,
    full: Option<[u8; 32]>,
    mtime_ms: i64,
) -> anyhow::Result<Option<repo::ingest::ExistingFileEntry>> {
    let hash = partial_blake3.to_string();
    let present = state
        .db
        .read(move |conn| {
            repo::ingest::list_present_by_fingerprint(conn, &hash, file_size, full, mtime_ms)
        })
        .await?;
    if present.is_empty() {
        return Ok(None);
    }
    let gone: Vec<String> = tokio::task::spawn_blocking(move || {
        present
            .into_iter()
            .filter(|m| {
                let root = Path::new(&m.root_path);
                let mut abs = root.to_path_buf();
                abs.extend(m.rel_path.split('/').filter(|s| !s.is_empty()));
                root.is_dir() && matches!(abs.try_exists(), Ok(false))
            })
            .map(|m| m.file_id)
            .collect()
    })
    .await?;
    if gone.is_empty() {
        return Ok(None);
    }
    let now_ms = Utc::now().timestamp_millis();
    state
        .db
        .write(move |conn| repo::ingest::mark_files_missing(conn, &gone, now_ms))
        .await?;
    let (fid, hash) = (folder_id.to_string(), partial_blake3.to_string());
    Ok(state
        .db
        .read(move |conn| {
            repo::ingest::find_missing_by_fingerprint(conn, &fid, &hash, file_size, full, mtime_ms)
        })
        .await?)
}

/// A cross-folder move of both files should preserve the original pair
/// regardless of watcher order. Probe just the expected partner, never a
/// whole directory. A matching filename alone is not evidence of a move.
async fn moved_partner(
    state: &Arc<AppState>,
    dest: &FolderRecord,
    rel: &str,
    missing: &repo::ingest::ExistingFileEntry,
) -> anyhow::Result<Option<repo::file_moves::PartnerMove>> {
    if missing.folder_id == dest.id {
        return Ok(None);
    }
    let source_id = missing.asset_id.clone();
    let Some((_, files, old, _)) = state
        .db
        .read(move |db| {
            repo::assets::get_asset_with_files(
                db,
                &truongphoto_core::RbacScope::AdminAll,
                &source_id,
            )
        })
        .await?
    else {
        return Ok(None);
    };
    if files.len() != 2 || old.is_offline || old.id != missing.folder_id {
        return Ok(None);
    }
    let Some(peer) = files
        .into_iter()
        .find(|f| f.id != missing.file_id && !f.rescan_required)
    else {
        return Ok(None);
    };
    if !verify_volume_online(state, &old).await? {
        return Ok(None);
    }
    let target_root = dest.root_path.clone();
    let old_rel = missing.rel_path.clone();
    let moved_rel = rel.to_owned();
    let partner = tokio::task::spawn_blocking(move || {
        let _background = truongphoto_core::process::background_priority();
        use crate::ingest::cache_mgr::safe_join_no_symlinks;
        let old_root = Path::new(&old.root_path);
        for source in [&peer.rel_path, &old_rel] {
            if safe_join_no_symlinks(old_root, source)?.try_exists().ok()? {
                return None;
            }
        }
        let sibling = Path::new(&peer.rel_path);
        let moved = Path::new(&moved_rel);
        let original_stem = Path::new(&old_rel).file_stem()?.to_str()?;
        let adjacent = if original_stem.eq_ignore_ascii_case(sibling.file_stem()?.to_str()?)
            && original_stem != moved.file_stem()?.to_str()?
        {
            moved.with_extension(sibling.extension()?)
        } else {
            moved.with_file_name(sibling.file_name()?)
        };
        let path = adjacent.to_str()?.replace('\\', "/");
        let file = safe_join_no_symlinks(Path::new(&target_root), &path)?;
        let before = std::fs::symlink_metadata(&file).ok()?;
        if !before.is_file() || before.len() != peer.file_size || path == moved_rel {
            return None;
        }
        let mtime_ms = system_time_to_ms(before.modified().ok());
        let content = scan_content(&file, peer.file_size).ok()?;
        let verified = if let Some(key) = peer.content_blake3 {
            content.full == Some(key)
        } else {
            peer.file_size <= truongphoto_core::fingerprint::COMPLETE_SAMPLE_BYTES
                || peer.mtime_ms == mtime_ms
        };
        if !verified || peer.partial_blake3 != content.sample {
            return None;
        }
        let after = std::fs::symlink_metadata(&file).ok()?;
        if !after.is_file()
            || after.len() != before.len()
            || after.modified().ok() != before.modified().ok()
        {
            return None;
        }
        Some(repo::file_moves::PartnerMove {
            file: peer,
            path,
            mtime_ms,
        })
    })
    .await?;
    Ok(partner)
}

async fn process_candidate_file(
    state: &Arc<AppState>,
    folder: &FolderRecord,
    thumbs_dir: &Path,
    cand: CandidateFile,
    origin: IngestOrigin<'_>,
) -> anyhow::Result<Option<Ingested>> {
    // One import per file at a time: an upload and the watcher's event for the same new file
    // would otherwise both decode it. The second one finds it recorded and stops here.
    let _same_file = state
        .cache_mgr
        .singleflight_lock(&format!("ingest:{}:{}", folder.id, cand.rel_path))
        .await;
    let (fid, rel) = (folder.id.clone(), cand.rel_path.clone());
    let recorded = state
        .db
        .read(move |conn| repo::ingest::get_folder_file_by_rel_path(conn, &fid, &rel))
        .await?;
    let recheck = if let IngestOrigin::Recheck(selected) = origin {
        // A queued request must not follow a move, import a new path or
        // restore a photo that someone has since moved to Trash.
        if !recorded.as_ref().is_some_and(|file| {
            file.asset_id == selected.asset_id
                && file.file_id == selected.id
                && file.rel_path == selected.rel_path
                && !file.is_missing
                && !file.trashed
                && !file.purge_claimed
        }) {
            return Ok(None);
        }
        Some((selected.clone(), folder.root_path.clone()))
    } else {
        None
    };
    if origin == IngestOrigin::Restore
        && !recorded
            .as_ref()
            .is_some_and(|file| file.rescan_required && !file.trashed && !file.purge_claimed)
    {
        // A second operation may have already scanned or trashed this file.
        return Ok(None);
    }
    let (size, mtime) = (cand.file_size, cand.mtime_ms);
    if let Some(ex) = &recorded {
        // Explicit writes can preserve the old timestamp and length. Routine
        // walks still skip unchanged files without opening the originals.
        let metadata_matches =
            !ex.is_missing && !ex.rescan_required && ex.file_size == size && ex.mtime_ms == mtime;
        if ex.purge_claimed
            || (!matches!(origin, IngestOrigin::Watcher | IngestOrigin::Recheck(_))
                && metadata_matches)
        {
            return Ok(Some(Ingested::unchanged(ex.asset_id.clone())));
        }
        if ex.trashed
            && ex.rescan_required
            && origin == IngestOrigin::Scan
            && ex.file_size == size
            && ex.mtime_ms == mtime
        {
            return Ok(Some(Ingested::unchanged(ex.asset_id.clone())));
        }
    }

    let abs_for_hash = cand.abs_path.clone();
    let keys = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let _background = truongphoto_core::process::background_priority();
        let keys = scan_content(&abs_for_hash, size)?;
        // A replacement by rename can leave our original handle unchanged.
        let current = std::fs::symlink_metadata(&abs_for_hash)?;
        if !current.is_file()
            || current.len() != size
            || current
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_millis() as i64 != mtime)
        {
            anyhow::bail!("File changed during import");
        }
        Ok(keys)
    })
    .await??;
    let partial_blake3 = keys.sample;
    let content_blake3 = keys.full;

    let mut rebuild_raw = false;
    let mut vacant = recorded.is_none();
    if let Some(old) = recorded {
        let comparison = old.compare(size, &partial_blake3, content_blake3);
        if old.trashed && comparison == ContentMatch::Unverified {
            // The old date is part of the guard against emptying Trash over
            // a different file. Do not advance it until the item is restored.
            let asset_id = old.asset_id.clone();
            if old.rescan_required {
                return Ok(Some(Ingested::unchanged(asset_id)));
            }
            if state
                .db
                .write(move |conn| repo::ingest::require_rescan_after_restore(conn, &old))
                .await?
            {
                return Ok(Some(Ingested::changed(asset_id)));
            }
            anyhow::bail!("Trash entry changed during import");
        }
        if old.is_missing && comparison == ContentMatch::Different {
            // A new photo saved at a recently removed path should not inherit
            // the old file's favourite, albums or people.
            purge_missing_files_matching(state, &folder.id, i64::MAX, Some(old.file_id)).await?;
            vacant = true;
        } else if comparison == ContentMatch::Same
            && recheck.is_some()
            && old.file_role == truongphoto_core::FileRole::Primary.as_str()
            && classify_path(&cand.abs_path) == Some(MediaCategory::Raw)
        {
            // A camera file can be unchanged but now have a better decoder.
            // Never promote a hidden RAW over the visible companion.
            rebuild_raw = true;
        } else if comparison == ContentMatch::Same && !old.rescan_required {
            // A remaining RAW or Live Photo movie can be byte-identical
            // while still needing its own thumbnail and metadata.
            let reappeared = old.is_missing;
            if !reappeared && old.mtime_ms == mtime {
                return Ok(Some(Ingested::unchanged(old.asset_id)));
            }
            let touch = move |conn: &mut truongphoto_db::rusqlite::Connection| {
                repo::ingest::touch_unchanged_file(conn, &old, mtime)
            };
            let touched = if reappeared {
                state.db.write(touch).await?
            } else {
                state.db.write_bookkeeping(touch).await?
            };
            if let Some(asset_id) = touched {
                return Ok(Some(Ingested {
                    asset_id,
                    changed: reappeared,
                }));
            }
        }
    }

    // A file already recorded at the destination is an edit, not a move.
    let mut missing_match = None;
    if vacant {
        let blake_lookup = partial_blake3.clone();
        let folder_lookup = folder.id.clone();
        missing_match = state
            .db
            .read(move |conn| {
                repo::ingest::find_missing_by_fingerprint(
                    conn,
                    &folder_lookup,
                    &blake_lookup,
                    size,
                    content_blake3,
                    mtime,
                )
            })
            .await?;
        if missing_match.is_none() {
            missing_match = claim_moved_away_file(
                state,
                &folder.id,
                &partial_blake3,
                size,
                content_blake3,
                mtime,
            )
            .await?;
        }
    }

    if let Some(missing) = missing_match {
        let partner = moved_partner(state, folder, &cand.rel_path, &missing).await?;
        let file_id = missing.file_id.clone();
        let new_folder_id = folder.id.clone();
        let new_rel = cand.rel_path.clone();
        let new_mtime = cand.mtime_ms;
        let now_ms = Utc::now().timestamp_millis();
        match state
            .db
            .write(move |conn| {
                repo::file_moves::move_file(
                    conn,
                    &file_id,
                    &new_folder_id,
                    &new_rel,
                    new_mtime,
                    now_ms,
                    partner.as_ref(),
                )
            })
            .await
        {
            Ok(result) => {
                if !result.refresh.is_empty() {
                    schedule_pending_refresh(state, result.refresh);
                }
                return Ok(Some(Ingested::changed(result.asset_id)));
            }
            // Another concurrent ingest/scan worker already relinked this missing row;
            // fall through to normal ingestion rather than dropping or deleting the file.
            Err(truongphoto_db::DbError::NotFound(_)) => {}
            Err(err) => return Err(err.into()),
        }
    }

    let Some(category) = classify_path(&cand.abs_path) else {
        return Ok(None);
    };
    let ext = normalized_extension(&cand.abs_path).unwrap_or_default();
    let mime_type = mime_for_extension(&ext).to_string();

    let cand_id = Uuid::new_v4().to_string();
    let p0 = &cand_id[0..2];
    let p1 = &cand_id[2..4];
    let thumb_rel = format!("{p0}/{p1}/{cand_id}.webp");
    let thumb_abs = thumbs_dir.join(p0).join(p1).join(format!("{cand_id}.webp"));

    let abs_for_media = cand.abs_path.clone();
    let thumb_out = thumb_abs.clone();
    // Administrators may refresh originals from several open folders.
    let permit = if recheck.is_some() {
        state.cache_mgr.acquire_image_decode_permit().await
    } else {
        None
    };
    let _thumbnail = state.resources.activity.thumbs.start();
    let check_after_decode = recheck.as_ref().map(|_| partial_blake3.clone());
    let (meta, thumb_res) = tokio::task::spawn_blocking(move || {
        let _held = permit;
        let _background = truongphoto_core::process::background_priority();
        let meta = extract_metadata(&abs_for_media);
        let thumb = generate_thumb_and_histogram(&abs_for_media, &thumb_out);
        if let Some(sample) = check_after_decode {
            // An explicit refresh must not replace a working preview and
            // its face assignments with an unreadable or mid-save file.
            let stable = thumb.is_ok()
                && scan_content(&abs_for_media, size)
                    .is_ok_and(|keys| keys.sample == sample && keys.full == content_blake3)
                && std::fs::symlink_metadata(&abs_for_media).is_ok_and(|m| {
                    m.is_file() && m.len() == size && system_time_to_ms(m.modified().ok()) == mtime
                });
            if !stable {
                let _ = std::fs::remove_file(&thumb_out);
                anyhow::bail!("Could not read a stable preview of the selected original");
            }
        }
        Ok::<_, anyhow::Error>((meta, thumb))
    })
    .await??;

    let meta = match meta {
        Ok(m) => m,
        Err(err) => {
            tracing::debug!(path = %cand.abs_path.display(), error = %err, "metadata extraction fallback");
            Default::default()
        }
    };

    let (thumb_rel_path, thumb_w, thumb_h, dhash64, placeholder) = match thumb_res {
        Ok(thumbnail) => (
            Some(thumb_rel),
            Some(thumbnail.width),
            Some(thumbnail.height),
            Some(thumbnail.dhash64),
            Some(repo::assets::ThumbStatsRow {
                avg_rgb: thumbnail.avg_rgb,
                thumbhash: thumbnail.thumbhash,
                sharpness: thumbnail.sharpness,
            }),
        ),
        Err(err) => {
            tracing::debug!(path = %cand.abs_path.display(), error = %err, "thumbnail generation skipped");
            (None, None, None, None, None)
        }
    };
    let thumb_ready = thumb_rel_path.is_some();

    let rel_path_obj = Path::new(&cand.rel_path);
    let parent_dir = rel_path_obj
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let lower_stem = rel_path_obj
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let (capture_at_ms, capture_tz_offset_m) = match meta.capture_at_ms {
        Some(ms) => (ms, meta.capture_tz_offset_m),
        None => fallback_capture_time(&cand.rel_path, cand.mtime_ms),
    };

    let ingest_data = repo::ingest::IngestedFileData {
        asset_id_hint: Some(cand_id),
        folder_id: folder.id.clone(),
        rel_path: cand.rel_path,
        mime_type,
        extension: ext,
        file_size: cand.file_size,
        mtime_ms: cand.mtime_ms,
        partial_blake3,
        content_blake3,
        capture_at_ms,
        capture_tz_offset_m,
        width: meta.width.or(thumb_w),
        height: meta.height.or(thumb_h),
        duration_ms: meta.duration_ms,
        thumb_rel_path,
        thumb_ready,
        dhash64,
        photo_meta: meta.photo_meta,
        raw_exif_json: None,
        video_meta: meta.video_meta,
        raw_probe_json: None,
        content_identifier: meta.content_identifier,
        embedded_video_offset: meta.embedded_video_offset,
        embedded_video_length: meta.embedded_video_length,
        is_raw: category == MediaCategory::Raw,
        is_video: category == MediaCategory::Video,
        is_livp: category == MediaCategory::Livp,
        parent_dir,
        lower_stem,
    };

    let write_file = move |tx: &truongphoto_db::rusqlite::Transaction<'_>| {
        if let Some((selected, root)) = &recheck {
            // Decoding can take time. Revalidate the selection in the write
            // transaction, including its folder, media state and visibility.
            let current = repo::assets::get_asset_with_files(
                tx,
                &truongphoto_core::RbacScope::AdminAll,
                &selected.asset_id,
            )?;
            if !current.is_some_and(|(_, files, folder, _)| {
                folder.root_path == *root && !folder.is_offline && files.contains(selected)
            }) {
                return Err(truongphoto_db::DbError::Transaction(
                    "Photo changed during refresh".into(),
                ));
            }
        }
        if rebuild_raw {
            let stats = placeholder.as_ref().ok_or_else(|| {
                truongphoto_db::DbError::Transaction("RAW preview unavailable".into())
            })?;
            repo::ingest::rebuild_raw_preview(tx, &ingest_data, stats)
        } else {
            repo::ingest::reconcile_scanned_file(tx, &ingest_data, placeholder.as_ref())
        }
    };
    let written = if origin == IngestOrigin::Scan {
        // Batched writes signal success only once the shared transaction
        // commits. Discard any provisional result on a failed commit.
        let output = Arc::new(Mutex::new(None));
        let out = output.clone();
        let committed = state
            .db
            .write_batched(move |tx| {
                *out.lock() = Some(write_file(tx)?);
                Ok(())
            })
            .await;
        let result = output.lock().take();
        committed.and_then(|()| {
            result.ok_or_else(|| truongphoto_db::DbError::Transaction("Missing scan result".into()))
        })
    } else {
        state
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let changed = write_file(&tx)?;
                tx.commit()?;
                Ok(changed)
            })
            .await
    };
    let changed = match written {
        Ok(changed) => changed,
        Err(err) => {
            if thumb_ready {
                let _ = tokio::fs::remove_file(&thumb_abs).await;
            }
            return Err(err.into());
        }
    };
    if let Err(err) = remove_unused_thumbnails(thumbs_dir, changed.obsolete_thumbnails).await {
        tracing::debug!(error=%err,"could not remove unused thumbnails");
    }
    if changed.replaced {
        if !changed.obsolete_cache.is_empty() {
            let default_paths = state.default_paths.clone();
            if let Ok(settings) = state
                .db
                .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
                .await
            {
                let _ = state
                    .cache_mgr
                    .discard_entries(changed.obsolete_cache, Path::new(&settings.cache_dir))
                    .await;
            }
        }
        state.ai.clear_decode_failure(&changed.asset_id);
        state.ai.notify_work();
    }
    Ok(Some(Ingested::changed(changed.asset_id)))
}

async fn remove_unused_thumbnails(thumbs_dir: &Path, unused: Vec<String>) -> anyhow::Result<()> {
    if unused.is_empty() {
        return Ok(());
    }
    let thumbs_dir = thumbs_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for rel in unused {
            if let Some(path) = crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, &rel) {
                let _ = std::fs::remove_file(path);
            }
        }
    })
    .await?;
    Ok(())
}

fn system_time_to_ms(time: Option<std::time::SystemTime>) -> i64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_else(|| Utc::now().timestamp_millis())
}

fn compute_rel_path(root_path: &Path, abs_path: &Path) -> Option<String> {
    let rel_buf = if let Ok(r) = abs_path.strip_prefix(root_path) {
        r.to_path_buf()
    } else {
        let canon_root = std::fs::canonicalize(root_path).ok()?;
        let canon_abs = std::fs::canonicalize(abs_path).ok()?;
        canon_abs.strip_prefix(&canon_root).ok()?.to_path_buf()
    };

    let parts: Vec<String> = rel_buf
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Capture time for a file with no embedded date: a date in the file name (camera / phone /
/// messenger naming, read as local time), else the file's modification time. Both carry the
/// computer's local UTC offset so local-day grouping puts them on the right date.
fn fallback_capture_time(rel_path: &str, mtime_ms: i64) -> (i64, Option<i32>) {
    if let Some(naive) = truongphoto_media::parse_filename_datetime(rel_path) {
        let (utc_ms, off_m) = truongphoto_media::naive_local_to_utc(naive);
        return (utc_ms, Some(off_m));
    }
    (
        mtime_ms,
        Some(truongphoto_media::local_offset_minutes_at(mtime_ms)),
    )
}

/// Backfills sub-second EXIF timestamps, editing `Software` / `ModifyDate`, and 64-bit `dhash64`
/// for pre-migration photos, then reconciles universal EXIF cross-folder stacks.
///
/// On startup, only read files still awaiting backfill. Keep file I/O
/// outside database transactions and bound the queue even on a large library.
pub async fn backfill_exif_and_stacks(
    state: Arc<AppState>,
    force: bool,
) -> Result<repo::stacks::StackReconcileReport, String> {
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await
        .map_err(|e| e.to_string())?;
    let thumbs_dir = PathBuf::from(settings.thumbnails_dir);

    const PAGE: u32 = 512;
    let through = state
        .db
        .read(repo::stacks::backfill_end)
        .await
        .map_err(|e| e.to_string())?;
    let mut after = i64::MIN;
    let mut reconcile = force;
    let mut changed = 0;
    while after < through && !state.shutdown_token.is_cancelled() {
        let candidates = state
            .db
            .read(move |conn| repo::stacks::backfill_page(conn, force, after, through, PAGE))
            .await
            .map_err(|e| e.to_string())?;
        let Some(last) = candidates.last() else { break };
        after = last.rowid;
        let done = candidates.len() < PAGE as usize;
        reconcile |= candidates.iter().any(|c| c.needs_stack_role);
        let updates = read_backfill_updates(&state, candidates, thumbs_dir.clone(), force).await?;
        if state.shutdown_token.is_cancelled() {
            break;
        }
        if !updates.is_empty() {
            changed += state
                .db
                .write(move |conn| repo::stacks::apply_backfill_page(conn, &updates))
                .await
                .map_err(|e| e.to_string())?;
        }
        if done {
            break;
        }
    }
    if state.shutdown_token.is_cancelled() {
        return Ok(repo::stacks::StackReconcileReport::default());
    }
    if !reconcile
        && changed == 0
        && !state
            .db
            .read(repo::stacks::stack_rules_outdated)
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(repo::stacks::StackReconcileReport::default());
    }
    // Release the writer between pages so sign-in and other interactive
    // writes can run. All group membership and cover changes stay atomic.
    let mut cursor = i64::MIN;
    while cursor < through {
        if state.shutdown_token.is_cancelled() {
            return Ok(repo::stacks::StackReconcileReport::default());
        }
        let Some(next) = state
            .db
            .write(move |conn| {
                repo::stacks::initialize_stack_ranks_page(conn, cursor, through, PAGE)
            })
            .await
            .map_err(|e| e.to_string())?
        else {
            break;
        };
        cursor = next;
    }
    if state.shutdown_token.is_cancelled() {
        return Ok(repo::stacks::StackReconcileReport::default());
    }
    let report = state
        .db
        .write(|conn| repo::stacks::reconcile_all_stacks(conn))
        .await
        .map_err(|e| e.to_string())?;

    tracing::info!(
        changed,
        scanned = report.scanned_photos,
        stacked = report.stacked_assets,
        groups = report.stack_groups,
        "universal EXIF stack reconciliation finished"
    );

    let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
        folder_id: "all".to_string(),
        action: "stacks_reconciled".to_string(),
    });

    Ok(report)
}

/// Re-reads EXIF (and a dHash from the thumbnail where missing) for backfill `candidates`.
async fn read_backfill_updates(
    state: &Arc<AppState>,
    candidates: Vec<repo::stacks::BackfillCandidateRow>,
    thumbs_dir: PathBuf,
    force: bool,
) -> Result<Vec<repo::stacks::BackfillUpdateRow>, String> {
    let shutdown = state.shutdown_token.clone();
    tokio::task::spawn_blocking(move || {
        let _background = truongphoto_core::process::background_priority();
        let mut out = Vec::with_capacity(candidates.len());
        for cand in candidates {
            if shutdown.is_cancelled() {
                break;
            }
            // A missing dHash alone can be repaired from a tiny thumbnail.
            // Don't spin up a photo drive or read RAW headers a second time.
            let meta = if force || cand.needs_stack_role {
                crate::ingest::cache_mgr::safe_join_no_symlinks(
                    Path::new(&cand.root_path),
                    &cand.rel_path,
                )
                .filter(|p| p.is_file())
                .and_then(|p| extract_metadata(&p).ok())
            } else {
                None
            };
            let dhash64 = if cand.needs_dhash {
                cand.thumb_rel_path
                    .as_deref()
                    .and_then(|p| crate::ingest::cache_mgr::safe_join_no_symlinks(&thumbs_dir, p))
                    .filter(|p| p.is_file())
                    .as_deref()
                    .and_then(truongphoto_media::compute_dhash64_from_file)
            } else {
                None
            };
            let (taken_at_ms, taken_at_has_subsec, software, exif_modified_at_ms) =
                match meta.as_ref().and_then(|m| m.photo_meta.as_ref()) {
                    Some(pm) => (
                        pm.taken_at_ms,
                        pm.taken_at_has_subsec,
                        pm.software.clone(),
                        pm.exif_modified_at_ms,
                    ),
                    None => (None, false, None, None),
                };
            let tz_offset_m = meta.as_ref().and_then(|m| m.capture_tz_offset_m);
            if dhash64.is_none()
                && taken_at_ms.is_none()
                && software.is_none()
                && exif_modified_at_ms.is_none()
                && !taken_at_has_subsec
            {
                continue;
            }
            out.push(repo::stacks::BackfillUpdateRow {
                asset_id: cand.asset_id,
                file_id: cand.file_id,
                media_revision: cand.media_revision,
                taken_at_ms,
                taken_at_has_subsec,
                tz_offset_m,
                software,
                exif_modified_at_ms,
                dhash64,
            });
        }
        out
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod scan_turn_tests {
    use super::ScanCoordinator;

    #[test]
    fn walk_retains_empty_files_and_never_marks_missing_on_an_incomplete_pass() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("writing.jpg"), []).unwrap();
        std::fs::write(root.join("saved.jpg"), [1, 2, 3]).unwrap();
        std::fs::write(root.join("returned.jpg"), [1, 2, 3]).unwrap();
        std::fs::create_dir(root.join("cache")).unwrap();
        std::fs::write(root.join("cache/skip.jpg"), [1, 2, 3]).unwrap();
        let mtime = system_time_to_ms(
            std::fs::metadata(root.join("saved.jpg"))
                .unwrap()
                .modified()
                .ok(),
        );
        let index = || {
            ["writing", "saved", "returned", "gone", "old"]
                .into_iter()
                .map(|id| {
                    (
                        format!("{id}.jpg"),
                        repo::ingest::IndexedFile {
                            file_id: id.into(),
                            file_size: 3,
                            mtime_ms: mtime,
                            is_missing: matches!(id, "old" | "returned"),
                            rescan_required: false,
                        },
                    )
                })
                .collect()
        };
        let pass = walk_folder_candidates(root, index(), &[PathBuf::from("cache")], &|| false);
        assert!(pass.saw_file && !pass.walk_had_errors);
        assert_eq!(pass.present, 3);
        assert_eq!(pass.missing_ids, ["gone"]);
        assert_eq!(pass.candidates.len(), 1);
        assert_eq!(pass.candidates[0].rel_path, "returned.jpg");

        let partial = walk_folder_candidates(root, index(), &[], &|| true);
        assert!(partial.walk_had_errors);
        assert!(partial.missing_ids.is_empty());
    }

    #[test]
    fn idle_turn_is_refused_while_a_scan_runs_or_waits() {
        let scanner = ScanCoordinator::new();
        {
            let _turn = scanner.try_idle_turn().expect("idle");
            assert!(scanner.try_idle_turn().is_none(), "held turn blocks a scan");
        }
        let running = scanner.one_at_a_time.try_acquire().expect("free");
        assert!(scanner.try_idle_turn().is_none(), "a running scan");
        drop(running);
        scanner.waiting.lock().insert("f".to_string(), 1);
        assert!(scanner.try_idle_turn().is_none(), "a queued scan");
        scanner.waiting.lock().clear();
        assert!(scanner.try_idle_turn().is_some());
    }
}
