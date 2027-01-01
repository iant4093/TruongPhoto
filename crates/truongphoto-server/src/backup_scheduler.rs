use crate::error::AppError;
use crate::state::AppState;
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio::task::JoinHandle;

/// A failed scheduled backup or incomplete cleanup, cleared on the next
/// scheduled success and visible to admins in Settings.
pub static LAST_SCHEDULED_BACKUP_ERROR: parking_lot::Mutex<Option<String>> =
    parking_lot::Mutex::new(None);
use tokio_util::sync::CancellationToken;
use truongphoto_core::BackupSnapshotView;
use truongphoto_db::{backup::snapshot_started_ms, repo};

const BACKUP_CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Only a successful snapshot of this library, still present under the
/// same name, can cover previous writes. This record is scoped to the host.
#[derive(Default)]
pub(crate) struct SnapshotRecord {
    latest: Option<(PathBuf, u64)>,
}

impl SnapshotRecord {
    fn covers(&self, latest: &BackupSnapshotView, generation: u64) -> bool {
        match &self.latest {
            Some((path, recorded)) => path == Path::new(&latest.path) && generation == *recorded,
            None => generation == 0,
        }
    }
}

fn modified_ms(path: &Path) -> Option<i64> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            i64::try_from(modified.as_millis()).ok()
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    }
}

/// True when the library has not changed since `latest` was taken, so another copy would be
/// identical. Any doubt (unreadable times, unknown snapshot name) counts as changed.
fn library_unchanged_since(db_path: &Path, covered: bool, latest: &BackupSnapshotView) -> bool {
    if !covered {
        return false;
    }
    let Some(started_ms) = snapshot_started_ms(&latest.filename) else {
        return false;
    };
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    let (Some(db_ms), Some(wal_ms)) = (modified_ms(db_path), modified_ms(Path::new(&wal))) else {
        return false;
    };
    // Margin for file systems that store times in 2-second steps.
    db_ms.max(wal_ms) < started_ms.saturating_sub(5_000)
}

/// Scans `backup_dir` for `library-*.db` snapshots and returns them sorted newest-first.
pub fn list_backup_snapshots(backup_dir: &Path) -> std::io::Result<Vec<BackupSnapshotView>> {
    let mut snapshots = Vec::new();
    for entry in std::fs::read_dir(backup_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(filename) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if snapshot_started_ms(&filename).is_none() {
            continue;
        }

        // A concurrent prune may remove one entry. Other I/O errors must not
        // turn an unreadable drive into an apparently empty, healthy history.
        let meta = match entry.metadata() {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let created_at_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);

        let companion = truongphoto_db::backup::companion_size(&path);
        snapshots.push(BackupSnapshotView {
            includes_vectors: companion.is_some(),
            filename,
            path: path.to_string_lossy().into_owned(),
            size_bytes: meta.len().saturating_add(companion.unwrap_or_default()),
            created_at_ms,
        });
    }

    snapshots.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.filename.cmp(&a.filename))
    });
    Ok(snapshots)
}

/// Evaluates whether a rolling backup is due according to `backup_interval_hours`
/// and runs `db.backup_to_dir` when elapsed.
pub async fn run_scheduled_backup_check(
    state: &Arc<AppState>,
) -> Result<Option<BackupSnapshotView>, AppError> {
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;

    if settings.backup_interval_hours == 0 {
        return Ok(None);
    }

    let backup_dir = PathBuf::from(&settings.backup_dir);
    let scan_dir = backup_dir.clone();
    let scan = tokio::task::spawn_blocking(move || list_backup_snapshots(&scan_dir))
        .await
        .map_err(|e| AppError::internal(format!("Backup directory scan failed: {e}")))?;
    let existing = match scan {
        Ok(items) => items,
        // The first backup creates its parent folder.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(AppError::internal(format!(
                "Could not read the backup directory: {err}"
            )))
        }
    };

    let interval_ms = i64::from(settings.backup_interval_hours)
        .saturating_mul(3_600)
        .saturating_mul(1_000);
    let now_ms = Utc::now().timestamp_millis();

    let db_path = state.db.db_path().to_path_buf();
    if let Some(latest) = existing.iter().find(|b| b.created_at_ms <= now_ms) {
        if now_ms.saturating_sub(latest.created_at_ms) < interval_ms {
            return Ok(None);
        }
        let Ok(record) = state.resources.backup_lock.try_lock() else {
            return Ok(None);
        };
        let covered = record.covers(latest, state.db.backup_generation());
        drop(record);
        let check_path = db_path;
        let check_latest = latest.clone();
        let unchanged = tokio::task::spawn_blocking(move || {
            library_unchanged_since(&check_path, covered, &check_latest)
        })
        .await
        .unwrap_or(false);
        if unchanged && (!settings.backup_vectors || latest.includes_vectors) {
            return Ok(None);
        }
    }

    let keep_count = usize::try_from(settings.backup_keep_count.max(1)).unwrap_or(7);
    let result = create_snapshot(state, backup_dir, keep_count, settings.backup_vectors).await?;
    *LAST_SCHEDULED_BACKUP_ERROR.lock() = result.retention_incomplete.then(|| {
        "Backup saved. Cleanup of older snapshots could not finish. Check the backup folder and permissions.".to_string()
    });

    let filename = result
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("library.db")
        .to_string();

    Ok(Some(BackupSnapshotView {
        includes_vectors: result.includes_vectors,
        filename,
        path: result.path.to_string_lossy().into_owned(),
        size_bytes: result.size_bytes,
        created_at_ms: result.created_at_ms,
    }))
}

/// Spawns the 15-minute cancellable rolling backup scheduler background task.
pub fn spawn_backup_scheduler(
    state: Arc<AppState>,
    shutdown_token: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(BACKUP_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate t=0 tick so startup remains instantaneous.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => break,
                _ = interval.tick() => {
                    let initialized = state
                        .db
                        .read(repo::settings::is_setup_completed)
                        .await
                        .unwrap_or(false);
                    if !initialized {
                        continue;
                    }
                    match run_scheduled_backup_check(&state).await {
                        Ok(Some(snapshot)) => {
                            tracing::info!(
                                filename = %snapshot.filename,
                                size_bytes = snapshot.size_bytes,
                                "scheduled rolling SQLite backup completed"
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            *LAST_SCHEDULED_BACKUP_ERROR.lock() = Some(err.message.clone());
                            tracing::warn!(error = ?err, "scheduled rolling SQLite backup failed");
                        }
                    }
                }
            }
        }
    })
}

pub async fn create_snapshot(
    state: &Arc<AppState>,
    dir: PathBuf,
    keep: usize,
    include_vectors: bool,
) -> Result<truongphoto_db::BackupResult, AppError> {
    let mut serial = state.resources.backup_lock.clone().lock_owned().await;
    let guard = if include_vectors {
        Some(state.ai.lock_vector_snapshot().await)
    } else {
        None
    };
    let path = state.db.db_path().to_path_buf();
    let generation = state.db.backup_generation();
    let vectors = include_vectors.then(|| state.ai.vectors_dir().to_path_buf());
    // Keep all guards alive if a browser disconnects during the file copy.
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let result = truongphoto_db::backup::backup_blocking(&path, &dir, keep, vectors.as_deref());
        if let Ok(snapshot) = &result {
            serial.latest = Some((snapshot.path.clone(), generation));
        }
        result
    })
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "backup worker interrupted");
        AppError::internal("The backup was interrupted.")
    })?
    .map_err(|err| match err {
        truongphoto_db::DbError::Conflict(message) => AppError::conflict(message),
        other => {
            tracing::error!(error = %other, "could not write library backup");
            AppError::internal("Could not save the backup. Check the backup folder, write permissions and free space.")
        }
    })?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_named_at(ms: i64) -> BackupSnapshotView {
        let at = chrono::DateTime::from_timestamp_millis(ms).expect("valid time");
        BackupSnapshotView {
            filename: format!("library-{}.db", at.format("%Y%m%d-%H%M%S-%3f")),
            path: String::new(),
            size_bytes: 1,
            includes_vectors: false,
            created_at_ms: ms,
        }
    }

    #[test]
    fn a_missing_or_unreadable_backup_folder_is_distinct_from_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(list_backup_snapshots(dir.path()).unwrap().is_empty());
        let path = dir.path().join("offline");
        assert_eq!(
            list_backup_snapshots(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        std::fs::write(&path, b"not a directory").unwrap();
        assert!(list_backup_snapshots(&path).is_err());
    }

    #[test]
    fn a_removed_snapshot_cannot_cover_more_recent_changes() {
        let mut latest = snapshot_named_at(1);
        latest.path = "backup.db".into();
        let mut record = SnapshotRecord::default();
        assert!(record.covers(&latest, 0));
        assert!(!record.covers(&latest, 4));
        record.latest = Some((PathBuf::from("backup.db"), 4));
        assert!(record.covers(&latest, 4));
        assert!(!record.covers(&latest, 5));
        latest.path = "previous.db".into();
        assert!(!record.covers(&latest, 4));
    }

    #[test]
    fn unchanged_library_is_not_backed_up_again() {
        let dir = std::env::temp_dir().join(format!("tp-backup-skip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db_path = dir.join("library.db");
        std::fs::write(&db_path, b"db").expect("db file");
        let now_ms = Utc::now().timestamp_millis();

        assert_eq!(
            snapshot_started_ms(&snapshot_named_at(now_ms).filename),
            Some(now_ms)
        );
        // Taken after the last change: nothing new to copy.
        assert!(library_unchanged_since(
            &db_path,
            true,
            &snapshot_named_at(now_ms + 60_000)
        ));
        // Taken before the last change, or with writes in this process since: back up.
        assert!(!library_unchanged_since(
            &db_path,
            true,
            &snapshot_named_at(now_ms - 60_000)
        ));
        assert!(!library_unchanged_since(
            &db_path,
            false,
            &snapshot_named_at(now_ms + 60_000)
        ));
        std::fs::write(dir.join("library.db-wal"), b"wal").expect("wal file");
        assert!(library_unchanged_since(
            &db_path,
            true,
            &snapshot_named_at(now_ms + 60_000)
        ));
        let mut unknown = snapshot_named_at(now_ms + 60_000);
        unknown.filename = "library-renamed.db".to_string();
        assert!(!library_unchanged_since(&db_path, true, &unknown));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
