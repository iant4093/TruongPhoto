use crate::ai::AiCoordinator;
use crate::error::AppError;
use crate::ingest::cache_mgr::{safe_join_no_symlinks, safe_join_relative, CacheManager};
use crate::state::AppState;
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use truongphoto_core::{AiTier, AssetFileView, PurgeReport};
use truongphoto_db::{repo, repo::assets::PurgeCandidate, rusqlite::Connection, DbHandle};
use truongphoto_media::volume::resolve_volume_identity;

const TRASH_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);
const DEFAULT_RETENTION_DAYS: i64 = 30;
const STALE_STAGING_PART_AGE: Duration = Duration::from_secs(6 * 3600);
const STALE_HLS_TMP_AGE: Duration = Duration::from_secs(3600);

/// Derived thumbnails, caches, face crops, and vector slots to clean up after asset rows are removed.
#[derive(Debug, Default)]
pub(crate) struct AssetCleanupArtifacts {
    pub thumb_rel_paths: Vec<String>,
    pub cache_rel_paths: Vec<String>,
    pub face_ids: Vec<String>,
    pub vision_vids: Vec<(AiTier, u32)>,
    pub face_vids: Vec<u32>,
    pub affected_people: Vec<String>,
}

impl AssetCleanupArtifacts {
    pub fn is_empty(&self) -> bool {
        self.thumb_rel_paths.is_empty()
            && self.cache_rel_paths.is_empty()
            && self.face_ids.is_empty()
            && self.vision_vids.is_empty()
            && self.face_vids.is_empty()
            && self.affected_people.is_empty()
    }
}

/// Collects derived thumbs, cache paths, face IDs, vector IDs, and affected people for `asset_ids`
/// BEFORE the `assets` rows are deleted or hidden.
pub(crate) fn collect_artifacts_for_assets(
    conn: &Connection,
    asset_ids: &[String],
) -> truongphoto_db::rusqlite::Result<AssetCleanupArtifacts> {
    let mut out = AssetCleanupArtifacts::default();
    if asset_ids.is_empty() {
        return Ok(out);
    }
    let mut people_set: HashSet<String> = HashSet::new();
    let mut face_vid_set: HashSet<u32> = HashSet::new();

    for aid in asset_ids {
        if let Ok(Some(rel)) = conn.query_row(
            "SELECT thumb_rel_path FROM assets WHERE id = ?1",
            [aid],
            |row| row.get::<_, Option<String>>(0),
        ) {
            out.thumb_rel_paths.push(rel);
        }

        {
            let mut stmt =
                conn.prepare("SELECT rel_path FROM lru_cache_entries WHERE asset_id = ?1")?;
            let rows = stmt.query_map([aid], |row| row.get::<_, String>(0))?;
            for rel in rows.flatten() {
                out.cache_rel_paths.push(rel);
            }
        }

        {
            let mut stmt = conn.prepare(
                "SELECT model_tier, vector_id FROM vision_embeddings WHERE asset_id = ?1",
            )?;
            let rows = stmt.query_map([aid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for r in rows.flatten() {
                if let (Ok(tier), Ok(vid)) = (r.0.parse::<AiTier>(), u32::try_from(r.1)) {
                    out.vision_vids.push((tier, vid));
                }
            }
        }

        {
            let mut stmt = conn.prepare(
                "SELECT f.id, COALESCE(fe.vector_id, f.vector_id) AS vid, f.person_id
                 FROM faces f
                 LEFT JOIN face_embeddings fe ON fe.face_id = f.id
                 WHERE f.asset_id = ?1",
            )?;
            let rows = stmt.query_map([aid], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            for (face_id, vid_opt, person_opt) in rows.flatten() {
                out.face_ids.push(face_id);
                if let Some(vid) = vid_opt.and_then(|v| u32::try_from(v).ok()) {
                    if face_vid_set.insert(vid) {
                        out.face_vids.push(vid);
                    }
                }
                if let Some(pid) = person_opt {
                    if people_set.insert(pid.clone()) {
                        out.affected_people.push(pid);
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Tombstones HNSW vectors and deletes derived thumbnails, cache entries, and face crops off the async runtime.
pub(crate) async fn reap_cleanup_artifacts(
    ai: Arc<AiCoordinator>,
    thumbnails_dir: PathBuf,
    cache_dir: PathBuf,
    artifacts: AssetCleanupArtifacts,
) {
    if artifacts.is_empty() {
        return;
    }
    let vector_guard = if artifacts.face_vids.is_empty() && artifacts.vision_vids.is_empty() {
        None
    } else {
        Some(ai.vector_cleanup.clone().read_owned().await)
    };
    let _ = tokio::task::spawn_blocking(move || {
        // One tombstone file write per index, not one per vector.
        let mut vision_by_tier: std::collections::HashMap<_, Vec<u32>> =
            std::collections::HashMap::new();
        for (tier, vid) in artifacts.vision_vids {
            vision_by_tier.entry(tier).or_default().push(vid);
        }
        for (tier, vids) in vision_by_tier {
            if let Ok(idx) = ai.vision_index(tier) {
                let _ = idx.mark_deleted_many(vids);
            }
        }
        let _ = ai.faces_index().mark_deleted_many(artifacts.face_vids);
        drop(vector_guard);
        for rel in artifacts.thumb_rel_paths {
            if let Some(p) = safe_join_relative(&thumbnails_dir, &rel) {
                let _ = std::fs::remove_file(p);
            }
        }
        for rel in artifacts.cache_rel_paths {
            if let Some(p) = safe_join_relative(&cache_dir, &rel) {
                if p.is_dir() {
                    let _ = std::fs::remove_dir_all(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        for face_id in artifacts.face_ids {
            if let Some(p0) = face_id.get(..2) {
                let rel = format!("faces/{p0}/{face_id}.webp");
                if let Some(p) = safe_join_relative(&cache_dir, &rel) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    })
    .await;
}

/// Reaps orphaned upload `.staging/*.part` files (>6h) and orphaned HLS temp dirs (>1h).
pub(crate) fn reap_stale_temp_files(uploads_dir: &Path, cache_dir: &Path) {
    let now = SystemTime::now();
    let staging_dir = uploads_dir.join(".staging");
    if let Ok(entries) = std::fs::read_dir(&staging_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("part") {
                if let Ok(meta) = entry.metadata() {
                    let age = meta
                        .modified()
                        .ok()
                        .and_then(|m| now.duration_since(m).ok())
                        .unwrap_or_default();
                    if age >= STALE_STAGING_PART_AGE {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }

    // Leftovers from interrupted video work: HLS build folders (`.{id}.tmp.{pid}.{nonce}`),
    // moved-aside old outputs (`.hls.old.*`) next to `hls/{shard}/{id}`, and Live Photo proxy
    // temp files (`.live-tmp-*.mp4`) inside `live/{shard}/{id}/`.
    let reap = |dir: &Path| {
        let Ok(items) = std::fs::read_dir(dir) else {
            return;
        };
        for item in items.flatten() {
            let name = item.file_name();
            if !is_cache_temp_name(&name.to_string_lossy()) {
                continue;
            }
            let Ok(meta) = item.metadata() else {
                continue;
            };
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .unwrap_or_default();
            if age >= STALE_HLS_TMP_AGE {
                let p = item.path();
                if p.is_dir() {
                    let _ = std::fs::remove_dir_all(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    };
    let subdirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|it| {
                it.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    };
    for shard in subdirs(&cache_dir.join("hls")) {
        reap(&shard);
    }
    for shard in subdirs(&cache_dir.join("live")) {
        for entry in subdirs(&shard) {
            reap(&entry);
        }
    }
}

/// Hidden temporary names written by the cache (atomic writes, HLS builds, Live Photo proxies).
fn is_cache_temp_name(name: &str) -> bool {
    name.starts_with('.')
        && (name.contains(".tmp-")
            || name.contains(".tmp.")
            || name.starts_with(".hls.old.")
            || name.starts_with(".live-tmp-"))
}

/// Values the user saw in the confirmation dialog, keyed by asset ID.
/// Old clients omit this field and still get the writer-side checks.
#[derive(Debug, serde::Deserialize)]
pub struct TrashReview {
    pub folder_id: String,
    pub deleted_at_ms: i64,
    pub allow_disk_delete: bool,
}

/// Permanently purges soft-deleted assets (all trashed assets if `asset_ids` is `None`).
///
/// Honors each folder's `allow_disk_delete` policy, verifies volume UUID & symlink safety,
/// re-checks trash status right before physical deletion, and aborts DB removal if disk unlink fails.
pub async fn purge_assets_inner(
    db: &DbHandle,
    thumbs_dir: &Path,
    cache_dir: &Path,
    cache_mgr: &CacheManager,
    ai: Option<&Arc<AiCoordinator>>,
    asset_ids: Option<Vec<String>>,
    expected: Option<HashMap<String, TrashReview>>,
) -> Result<PurgeReport, AppError> {
    let count = asset_ids.as_ref().map(Vec::len);
    let selected = db
        .read(move |conn| repo::assets::purge_headers(conn, asset_ids.as_deref(), i64::MAX))
        .await?;
    if let Some(review) = expected {
        if count != Some(review.len())
            || selected.len() != review.len()
            || !selected.iter().all(|item| {
                review.get(&item.asset_id).is_some_and(|r| {
                    r.folder_id == item.folder_id
                        && r.deleted_at_ms == item.deleted_at_ms
                        && r.allow_disk_delete == item.allow_disk_delete
                })
            })
        {
            return Err(AppError::conflict(
                "Trash or a folder setting changed. Review the updated selection before trying again.",
            ));
        }
    }
    purge_selected(db, thumbs_dir, cache_dir, cache_mgr, ai, selected).await
}

async fn purge_selected(
    db: &DbHandle,
    thumbs_dir: &Path,
    cache_dir: &Path,
    cache_mgr: &CacheManager,
    ai: Option<&Arc<AiCoordinator>>,
    selected: Vec<PurgeCandidate>,
) -> Result<PurgeReport, AppError> {
    let mut candidates = selected.into_iter().peekable();
    let mut report = PurgeReport::default();
    while candidates.peek().is_some() {
        // Keep only one batch of original-file and sidecar metadata in memory.
        let mut batch = candidates.by_ref().take(128).collect::<Vec<_>>();
        let files = db
            .read(move |conn| {
                repo::assets::load_purge_files(conn, &mut batch)?;
                Ok(batch)
            })
            .await?;
        let part = purge_batch(db, thumbs_dir, cache_dir, cache_mgr, ai, files).await?;
        report.purged_count += part.purged_count;
        report.disk_deleted_files += part.disk_deleted_files;
        report.db_only_assets += part.db_only_assets;
        report.partial_errors.extend(part.partial_errors);
    }
    Ok(report)
}

async fn purge_batch(
    db: &DbHandle,
    thumbs_dir: &Path,
    cache_dir: &Path,
    cache_mgr: &CacheManager,
    ai: Option<&Arc<AiCoordinator>>,
    candidates: Vec<PurgeCandidate>,
) -> Result<PurgeReport, AppError> {
    let mut report = PurgeReport::default();
    let overlapping = if candidates.iter().any(|c| c.allow_disk_delete) {
        overlapping_folder_ids(db).await
    } else {
        None
    };

    for candidate in candidates {
        if !matches!(candidate.purge_claim, 0 | 2) {
            report.partial_errors.push(format!(
                "Cleanup is already in progress for {}",
                candidate.asset_id
            ));
            continue;
        }
        if candidate.is_offline {
            report.partial_errors.push(format!(
                "Skipped asset {} because folder {} is offline",
                candidate.asset_id, candidate.folder_id
            ));
            continue;
        }

        let thumb_to_delete = candidate
            .thumb_rel_path
            .as_deref()
            .and_then(|rel| safe_join_relative(thumbs_dir, rel));

        if !candidate.allow_disk_delete {
            let selected = candidate.clone();
            let aid = candidate.asset_id.clone();
            let faces_idx = ai.map(|a| Arc::clone(a.faces_index()));
            let now_ms = Utc::now().timestamp_millis();
            let (purged, artifacts) = db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    if !repo::assets::still_purgeable(&tx, &selected)? {
                        return Ok((false, AssetCleanupArtifacts::default()));
                    }
                    let artifacts = collect_artifacts_for_assets(&tx, std::slice::from_ref(&aid))?;
                    let purged = repo::assets::delete_purged_asset_records(&tx, &aid, true)?;
                    if purged {
                        if let Some(ref faces) = faces_idx {
                            for pid in &artifacts.affected_people {
                                let _ = crate::routes::people::recompute_person_centroid(
                                    &tx, faces, pid, now_ms,
                                );
                            }
                        }
                    }
                    tx.commit()?;
                    Ok((purged, artifacts))
                })
                .await?;
            if purged {
                if let Some(thumb) = thumb_to_delete {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = std::fs::remove_file(&thumb);
                    })
                    .await;
                }
                let _ = cache_mgr
                    .purge_asset_cache(&candidate.asset_id, cache_dir)
                    .await;
                if let Some(ai_ref) = ai {
                    reap_cleanup_artifacts(
                        Arc::clone(ai_ref),
                        thumbs_dir.to_path_buf(),
                        cache_dir.to_path_buf(),
                        artifacts,
                    )
                    .await;
                }
                report.purged_count += 1;
                report.db_only_assets += 1;
            } else {
                report.partial_errors.push(if candidate.purge_claim == 2 {
                    format!("Some originals of {} may already have moved. Check the folder’s disk deletion setting before retrying.", candidate.asset_id)
                } else {
                    format!("Skipped {} because its Trash entry or folder changed", candidate.asset_id)
                });
            }
            continue;
        }

        // A folder that contains (or sits inside) another library folder means the same
        // physical file can belong to two assets: never delete from disk there.
        if overlapping
            .as_ref()
            .is_none_or(|ids| ids.contains(&candidate.folder_id))
        {
            report.partial_errors.push(format!(
                "Kept the files of asset {} on disk because its folder overlaps another library folder",
                candidate.asset_id
            ));
            continue;
        }

        let candidate = Arc::new(candidate);
        let check = Arc::clone(&candidate);
        let selected = match tokio::task::spawn_blocking(move || prepare_disk_move(&check))
            .await
            .map_err(|e| AppError::internal(e.to_string()))?
        {
            Ok(files) => files,
            Err(error) => {
                report.partial_errors.push(format!(
                    "Kept asset {} in Trash: {error}",
                    candidate.asset_id
                ));
                continue;
            }
        };

        // Claim only after checking every original. The transaction verifies
        // this is still the same trash event, folder and set of files.
        let claim = Arc::clone(&candidate);
        let claimed = db
            .write_bookkeeping(move |conn| repo::assets::claim_for_file_move(conn, &claim))
            .await?;
        if !claimed {
            report.partial_errors.push(format!(
                "Skipped asset {} because its Trash entry or folder changed",
                candidate.asset_id
            ));
            continue;
        }

        let moving = Arc::clone(&candidate);
        let (deleted_count, file_errors, physical_failed) =
            tokio::task::spawn_blocking(move || {
                let mut deleted = 0u64;
                let mut errs = Vec::new();
                let mut disk_fail = false;
                for index in selected {
                    let file = &moving.files[index];
                    match delete_physical_file(Path::new(&moving.folder_root_path), file) {
                        Ok(true) => deleted += 1,
                        Ok(false) => {}
                        Err(e) => {
                            disk_fail = true;
                            errs.push(format!("Kept {}: {e}", file.rel_path));
                            break;
                        }
                    }
                }
                (deleted, errs, disk_fail)
            })
            .await
            .map_err(|e| AppError::internal(format!("Trash purge worker failed: {e}")))?;

        report.partial_errors.extend(file_errors);
        report.disk_deleted_files += deleted_count;

        // If any physical file failed to delete (e.g. Windows sharing violation), keep the asset
        // in Trash so it does not silently resurrect on the next folder scan.
        // If the drive vanished while files were being moved, "already gone" may just mean
        // "unplugged": keep the records so the photos aren't re-imported as new later.
        let root_check = PathBuf::from(&candidate.folder_root_path);
        let still_there = tokio::task::spawn_blocking(move || root_check.is_dir())
            .await
            .unwrap_or(false);
        if !still_there {
            report.partial_errors.push(format!(
                "The drive disappeared while moving {}",
                candidate.asset_id
            ));
        }
        let physical_failed = physical_failed || !still_there;
        if physical_failed {
            if deleted_count == 0 && candidate.purge_claim == 0 {
                // Nothing moved: give the photo back to Trash so it can be restored as usual.
                let aid = candidate.asset_id.clone();
                db.write_bookkeeping(move |conn| repo::assets::release_purge_claim(conn, &aid))
                    .await?;
            } else {
                // Some files already went to the Recycle Bin: mark it so Restore can't bring
                // back a photo with missing files, while a later Empty Trash can finish it.
                let aid = candidate.asset_id.clone();
                db.write_bookkeeping(move |conn| repo::assets::mark_purge_partial(conn, &aid))
                    .await?;
                report.partial_errors.push(format!(
                    "Photo {} was only partly moved to {SYSTEM_TRASH}; it stays in Trash",
                    candidate.asset_id
                ));
            }
            continue;
        }

        let aid = candidate.asset_id.clone();
        let faces_idx = ai.map(|a| Arc::clone(a.faces_index()));
        let now_ms = Utc::now().timestamp_millis();
        let finalized = db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let artifacts = collect_artifacts_for_assets(&tx, std::slice::from_ref(&aid))?;
                let purged = repo::assets::delete_purged_asset_records(&tx, &aid, false)?;
                if purged {
                    if let Some(ref faces) = faces_idx {
                        for pid in &artifacts.affected_people {
                            let _ = crate::routes::people::recompute_person_centroid(
                                &tx, faces, pid, now_ms,
                            );
                        }
                    }
                }
                tx.commit()?;
                Ok((purged, artifacts))
            })
            .await;
        let (purged, artifacts) = match finalized {
            Ok(done) => done,
            Err(err) => {
                // Leave the asset retryable if a write fails after files moved.
                let aid = candidate.asset_id.clone();
                let _ = db
                    .write_bookkeeping(move |conn| repo::assets::mark_purge_partial(conn, &aid))
                    .await;
                return Err(err.into());
            }
        };

        if purged {
            if let Some(thumb) = thumb_to_delete {
                if let Err(e) = tokio::fs::remove_file(&thumb).await {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        report.partial_errors.push(format!(
                            "Failed to remove thumbnail {}: {e}",
                            thumb.display()
                        ));
                    }
                }
            }
            if let Err(e) = cache_mgr
                .purge_asset_cache(&candidate.asset_id, cache_dir)
                .await
            {
                report.partial_errors.push(format!(
                    "Failed to purge cache for {}: {e}",
                    candidate.asset_id
                ));
            }

            if let Some(ai_ref) = ai {
                reap_cleanup_artifacts(
                    Arc::clone(ai_ref),
                    thumbs_dir.to_path_buf(),
                    cache_dir.to_path_buf(),
                    artifacts,
                )
                .await;
            }
            report.purged_count += 1;
        }
    }

    Ok(report)
}

/// Purges only the trash events that were already expired at the start of this sweep.
pub async fn run_trash_retention_sweep(
    db: &DbHandle,
    thumbs_dir: &Path,
    cache_dir: &Path,
    cache_mgr: &CacheManager,
    ai: Option<&Arc<AiCoordinator>>,
    retention_days: i64,
) -> Result<PurgeReport, AppError> {
    let cutoff_ms = Utc::now()
        .timestamp_millis()
        .saturating_sub(retention_days.max(0).saturating_mul(86_400_000));
    let selected = db
        .read(move |conn| repo::assets::purge_headers(conn, None, cutoff_ms))
        .await?;
    purge_selected(db, thumbs_dir, cache_dir, cache_mgr, ai, selected).await
}

/// Spawns the hourly cancellable 30-day automatic trash retention sweep background task.
pub fn spawn_trash_gc_task(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TRASH_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate t=0 tick so startup remains instantaneous.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = state.shutdown_token.cancelled() => break,
                _ = interval.tick() => {
                    let default_paths = state.default_paths.clone();
                    let settings = match state
                        .db
                        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
                        .await
                    {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to load settings for trash GC");
                            continue;
                        }
                    };

                    let now_ms = Utc::now().timestamp_millis();
                    let _ = state
                        .db
                        .write(move |conn| repo::sessions::prune_expired_sessions(conn, now_ms))
                        .await;
                    // The job history otherwise only shrinks at startup; a library left
                    // running for weeks keeps adding scan and AI job rows.
                    let _ = state
                        .db
                        .write_bookkeeping(move |conn| repo::jobs::prune_old_jobs(conn, now_ms))
                        .await;
                    // The security log keeps a year.
                    let _ = state
                        .db
                        .write_bookkeeping(move |conn| {
                            repo::settings::prune_old_audit_log(conn, now_ms)
                        })
                        .await;
                    crate::ingest::scanner::purge_stale_missing_files(&state).await;
                    // Keep query plans current as the library grows, and let the write-ahead
                    // log shrink back (it is capped by `journal_size_limit`).
                    let _ = state
                        .db
                        .write_bookkeeping(|conn| {
                            conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(PASSIVE);")?;
                            Ok(())
                        })
                        .await;

                    if let Ok(_guard) = state.trash_lock.try_lock() {
                        match run_trash_retention_sweep(
                            &state.db,
                            Path::new(&settings.thumbnails_dir),
                            Path::new(&settings.cache_dir),
                            &state.cache_mgr,
                            Some(&state.ai),
                            DEFAULT_RETENTION_DAYS,
                        ).await {
                            Ok(report) => {
                                if report.purged_count > 0 || report.disk_deleted_files > 0 {
                                    let _ = state.ws_tx.send(truongphoto_core::WsServerEvent::FolderChanged {
                                        folder_id: "all".into(), action: "purged".into()
                                    });
                                }
                                if !report.partial_errors.is_empty() {
                                    tracing::warn!(issues=report.partial_errors.len(), "trash retention sweep skipped some files");
                                }
                            }
                            Err(err) => tracing::warn!(error = ?err, "trash retention sweep failed"),
                        }
                    }

                    let uploads_dir = PathBuf::from(&settings.managed_uploads_dir);
                    let cache_dir = PathBuf::from(&settings.cache_dir);
                    let _ = tokio::task::spawn_blocking(move || {
                        reap_stale_temp_files(&uploads_dir, &cache_dir);
                    })
                    .await;
                }
            }
        }
    })
}

/// Whether the file on disk still is the one recorded (same size and modified time; FAT and
/// network drives round times to 2 s).
fn file_matches_record(meta: &std::fs::Metadata, size: u64, mtime_ms: i64) -> bool {
    let disk_mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok());
    // FAT/exFAT store local time, so a daylight-saving change can shift a file's time by
    // exactly an hour or two without it changing.
    let same_time = |m: i64| {
        let diff = m.abs_diff(mtime_ms);
        let off_hour = diff % 3_600_000;
        diff <= 2_000 || (diff <= 7_202_000 && (off_hour <= 2_000 || 3_600_000 - off_hour <= 2_000))
    };
    meta.is_file() && meta.len() == size && disk_mtime.is_some_and(same_time)
}

/// Library folders whose root contains, or sits inside, another library folder. `None` when the
/// folders can't be read (callers then keep files on disk).
async fn overlapping_folder_ids(db: &DbHandle) -> Option<HashSet<String>> {
    let folders = db
        .read(|conn| repo::folders::list_folders(conn, &truongphoto_core::RbacScope::AdminAll))
        .await
        .ok()?;
    tokio::task::spawn_blocking(move || {
        let canon = |p: &Path| truongphoto_core::process::comparable_path(p);
        let roots: Vec<(String, PathBuf, bool)> = folders
            .iter()
            .map(|f| {
                (
                    f.id.clone(),
                    canon(Path::new(&f.root_path)),
                    f.is_managed_uploads,
                )
            })
            .collect();
        let mut out = HashSet::new();
        for (id, root, managed) in &roots {
            if roots.iter().any(|(other_id, other, other_managed)| {
                if other_id == id {
                    return false;
                }
                // Managed Uploads may sit inside a library folder: scans skip it there, so each
                // file belongs to exactly one of them and both stay safe to purge.
                let nested_uploads = (*other_managed && other.starts_with(root) && other != root)
                    || (*managed && root.starts_with(other) && root != other);
                !nested_uploads && (other.starts_with(root) || root.starts_with(other))
            }) {
                out.insert(id.clone());
            }
        }
        out
    })
    .await
    .ok()
}

/// A missing file stays out of this operation, even if a new photo later
/// appears at its former path. Other metadata failures leave the group intact.
fn verified_file(root: &Path, file: &AssetFileView) -> std::io::Result<Option<PathBuf>> {
    let path = safe_join_no_symlinks(root, &file.rel_path)
        .ok_or_else(|| std::io::Error::other("the original path is inaccessible or has changed"))?;
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file_matches_record(&metadata, file.file_size, file.mtime_ms)
        || (!file.partial_blake3.is_empty()
            && truongphoto_core::fingerprint::partial_blake3_path(&path)
                .map_err(std::io::Error::other)?
                != file.partial_blake3)
    {
        return Err(std::io::Error::other(
            "the file changed after it was moved to Trash",
        ));
    }
    Ok(Some(path))
}

fn prepare_disk_move(candidate: &PurgeCandidate) -> Result<Vec<usize>, String> {
    let root = Path::new(&candidate.folder_root_path);
    if !root.is_dir() {
        return Err("the folder is unavailable".into());
    }
    if let Some(expected) = candidate.folder_volume_uuid.as_deref() {
        if resolve_volume_identity(root).volume_uuid.as_deref() != Some(expected) {
            return Err("the drive no longer matches the library folder".into());
        }
    }
    let mut files = Vec::new();
    for (index, file) in candidate.files.iter().enumerate() {
        if file.folder_id == candidate.folder_id
            && !file.is_missing
            && verified_file(root, file)
                .map_err(|e| format!("{}: {e}", file.rel_path))?
                .is_some()
        {
            files.push(index);
        }
    }
    Ok(files)
}

/// What the system trash that emptied photos go to is called on this computer.
pub(crate) const SYSTEM_TRASH: &str = if cfg!(target_os = "macos") {
    "the Mac's Trash"
} else {
    "the Recycle Bin"
};

/// Moves `path` to the system Recycle Bin / Trash. Never deletes permanently: if the system
/// trash can't take the file, it stays where it is and the error is reported.
fn delete_physical_file(root: &Path, file: &AssetFileView) -> std::io::Result<bool> {
    let attempts = if cfg!(windows) { 4 } else { 1 };
    let mut last_err: Option<std::io::Error> = None;
    // On a Mac, move to the Trash through the file manager directly: the default asks Finder
    // via scripting, which needs an extra permission prompt and plays a sound for every file.
    #[cfg(target_os = "macos")]
    let trash_ctx = {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut ctx = trash::TrashContext::new();
        ctx.set_delete_method(DeleteMethod::NsFileManager);
        ctx
    };
    #[cfg(not(target_os = "macos"))]
    let trash_ctx = trash::TrashContext::new();

    for attempt in 0..attempts {
        // A retry may follow a sharing violation or a slow shell operation.
        let Some(path) = verified_file(root, file)? else {
            return Ok(false);
        };
        #[cfg(windows)]
        let trash_target = {
            let s = path.to_string_lossy();
            s.strip_prefix(r"\\?\")
                .filter(|p| p.len() < 260 && !p.starts_with("UNC\\"))
                .map(PathBuf::from)
                .unwrap_or_else(|| path.clone())
        };
        #[cfg(not(windows))]
        let trash_target = path.clone();
        match trash_ctx.delete(&trash_target) {
            Ok(()) => return Ok(true),
            Err(e) => {
                if !path.try_exists()? {
                    return Ok(false);
                }
                last_err = Some(std::io::Error::other(format!(
                    "couldn't be moved to {SYSTEM_TRASH} (network shares and some USB drives don't have one), so it was kept: {e}"
                )));
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(80 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| std::io::Error::other(format!("failed to move file to {SYSTEM_TRASH}"))))
}

#[cfg(test)]
mod purge_tests {
    use super::*;

    #[tokio::test]
    async fn paired_snapshot_holds_back_later_deletions_until_the_copy_is_complete() {
        let root = tempfile::tempdir().unwrap();
        let ai = Arc::new(AiCoordinator::new(
            root.path().join("vectors"),
            root.path().join("models"),
            Arc::new(truongphoto_ai::AiPipeline::deterministic_test()),
        ));
        let snapshot = ai.lock_vector_snapshot().await;
        assert!(ai.worker_lock.try_lock().is_err());
        let cleanup = reap_cleanup_artifacts(
            ai.clone(),
            root.path().join("thumbs"),
            root.path().join("cache"),
            AssetCleanupArtifacts {
                face_vids: vec![4],
                vision_vids: vec![(AiTier::Tier1, 7)],
                ..Default::default()
            },
        );
        tokio::pin!(cleanup);
        assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
        assert_eq!(ai.faces_index().tombstone_len(), 0);
        drop(snapshot);
        cleanup.await;
        assert_eq!(ai.faces_index().tombstone_len(), 1);
        let idx = ai.vision_index(AiTier::Tier1).unwrap();
        assert_eq!(idx.tombstone_len(), 1);
        assert!(!idx.graph_loaded());
    }

    #[test]
    fn only_preflighted_regular_files_with_unchanged_contents_can_move() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let original = root.join("one.jpg");
        std::fs::write(&original, b"first").unwrap();
        let modified = original
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let file = AssetFileView {
            id: "one".into(),
            asset_id: "photo".into(),
            folder_id: "library".into(),
            rel_path: "one.jpg".into(),
            file_role: truongphoto_core::FileRole::Primary,
            mime_type: "image/jpeg".into(),
            extension: "jpg".into(),
            file_size: 5,
            mtime_ms: modified,
            partial_blake3: truongphoto_core::fingerprint::partial_blake3_path(&original).unwrap(),
            content_identifier: None,
            embedded_video_offset: None,
            embedded_video_length: None,
            is_missing: false,
        };
        let mut absent = file.clone();
        absent.rel_path = "later.jpg".into();
        let candidate = PurgeCandidate {
            asset_id: "photo".into(),
            folder_id: "library".into(),
            folder_root_path: root.to_string_lossy().into_owned(),
            folder_volume_uuid: None,
            allow_disk_delete: true,
            is_offline: false,
            thumb_rel_path: None,
            files: vec![file.clone(), absent],
            deleted_at_ms: 12,
            purge_claim: 0,
        };
        let plan = prepare_disk_move(&candidate).unwrap();
        std::fs::write(root.join("later.jpg"), b"other").unwrap();
        assert_eq!(plan, [0]);
        // A different same-length file replaced the first during a shell delay.
        std::fs::write(&original, b"other").unwrap();
        assert!(verified_file(root, &file).is_err());
        assert!(prepare_disk_move(&candidate).is_err());
        assert_eq!(std::fs::read(&original).unwrap(), b"other");
        let mut folder = file;
        folder.rel_path = "folder.jpg".into();
        std::fs::create_dir(root.join(&folder.rel_path)).unwrap();
        assert!(verified_file(root, &folder).is_err());
    }
}
