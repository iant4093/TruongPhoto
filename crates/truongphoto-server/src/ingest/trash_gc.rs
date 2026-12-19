use crate::ai::AiCoordinator;
use crate::error::AppError;
use crate::ingest::cache_mgr::{safe_join_no_symlinks, safe_join_relative, CacheManager};
use crate::state::AppState;
use chrono::Utc;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use truongphoto_core::{AiTier, PurgeReport};
use truongphoto_db::{repo, rusqlite::Connection, DbHandle};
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
            if face_id.len() >= 2 {
                let p0 = &face_id[..2];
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
    asset_ids: Option<&[String]>,
) -> Result<PurgeReport, AppError> {
    let ids_owned = asset_ids.map(|s| s.to_vec());
    let candidates = db
        .read(move |conn| repo::assets::get_assets_for_purge(conn, ids_owned.as_deref()))
        .await?;

    let mut report = PurgeReport::default();
    let overlapping = overlapping_folder_ids(db).await;

    for candidate in candidates {
        if candidate.is_offline {
            report.partial_errors.push(format!(
                "Skipped asset {} because folder {} is offline",
                candidate.asset_id, candidate.folder_id
            ));
            continue;
        }

        // Re-check right before purging so a concurrent Restore cannot be destroyed.
        let aid_check = candidate.asset_id.clone();
        let still_trashed = db
            .read(move |conn| repo::assets::is_asset_trashed(conn, &aid_check))
            .await?;
        if !still_trashed {
            continue;
        }

        let thumb_to_delete = candidate
            .thumb_rel_path
            .as_deref()
            .and_then(|rel| safe_join_relative(thumbs_dir, rel));

        if !candidate.allow_disk_delete {
            let aid = candidate.asset_id.clone();
            let faces_idx = ai.map(|a| Arc::clone(a.faces_index()));
            let now_ms = Utc::now().timestamp_millis();
            let (purged, artifacts) = db
                .write(move |conn| {
                    let tx = conn.transaction()?;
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
            }
            continue;
        }

        let root_path = PathBuf::from(&candidate.folder_root_path);
        if !root_path.is_dir() {
            report.partial_errors.push(format!(
                "Skipped asset {} because folder path {} is unavailable",
                candidate.asset_id, candidate.folder_root_path
            ));
            continue;
        }

        if let Some(expected_vol) = candidate.folder_volume_uuid.as_deref() {
            let root_for_vol = root_path.clone();
            let actual_vol =
                tokio::task::spawn_blocking(move || resolve_volume_identity(&root_for_vol))
                    .await
                    .ok()
                    .and_then(|v| v.volume_uuid);
            if actual_vol.as_deref() != Some(expected_vol) {
                report.partial_errors.push(format!(
                    "Skipped asset {} because volume UUID did not match folder {}",
                    candidate.asset_id, candidate.folder_id
                ));
                continue;
            }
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

        let mut files_to_delete: Vec<(PathBuf, u64, i64, String)> =
            Vec::with_capacity(candidate.files.len());
        let mut symlink_blocked = false;
        // Only files recorded in this folder and last seen present: anything else is left alone.
        for f in candidate
            .files
            .iter()
            .filter(|f| f.folder_id == candidate.folder_id && !f.is_missing)
        {
            if let Some(safe) = safe_join_no_symlinks(&root_path, &f.rel_path) {
                files_to_delete.push((safe, f.file_size, f.mtime_ms, f.partial_blake3.clone()));
            } else {
                symlink_blocked = true;
                report.partial_errors.push(format!(
                    "Skipped unsafe or symlinked path '{}' for asset {}",
                    f.rel_path, candidate.asset_id
                ));
            }
        }
        if symlink_blocked {
            continue;
        }

        // Claim the photo before touching its files: a Restore arriving while files are being
        // moved to the Recycle Bin must not "succeed" for a photo whose files are gone.
        let claim_id = candidate.asset_id.clone();
        let claimed = db
            .write_bookkeeping(move |conn| repo::assets::claim_trashed_for_purge(conn, &claim_id))
            .await?;
        if !claimed {
            continue;
        }

        let (deleted_count, file_errors, physical_failed) =
            tokio::task::spawn_blocking(move || {
                let mut deleted = 0u64;
                let mut errs = Vec::new();
                let mut disk_fail = false;
                // Only delete exactly what was trashed: a file replaced or edited since (for
                // example a new photo saved under the same name) is kept, with the asset left
                // in Trash for the user to look at.
                for (path, size, mtime_ms, hash) in &files_to_delete {
                    if let Ok(meta) = std::fs::metadata(path) {
                        let same_content = || {
                            hash.is_empty()
                                || truongphoto_core::fingerprint::partial_blake3_path(path)
                                    .is_ok_and(|h| h == *hash)
                        };
                        if !file_matches_record(&meta, *size, *mtime_ms) || !same_content() {
                            disk_fail = true;
                            errs.push(format!(
                                "Kept {} because it changed after it was moved to Trash",
                                path.display()
                            ));
                        }
                    }
                }
                if disk_fail {
                    return (deleted, errs, disk_fail);
                }
                for (path, _, _, _) in files_to_delete {
                    if !path.exists() {
                        continue;
                    }
                    match delete_physical_file(&path) {
                        Ok(true) => deleted += 1,
                        Ok(false) => {}
                        Err(e) => {
                            disk_fail = true;
                            errs.push(format!("Failed to delete {}: {e}", path.display()));
                        }
                    }
                }
                if !disk_fail {
                    if let Some(thumb) = thumb_to_delete {
                        if thumb.exists() {
                            if let Err(e) = std::fs::remove_file(&thumb) {
                                if e.kind() != std::io::ErrorKind::NotFound {
                                    errs.push(format!(
                                        "Failed to remove thumbnail {}: {e}",
                                        thumb.display()
                                    ));
                                }
                            }
                        }
                    }
                }
                (deleted, errs, disk_fail)
            })
            .await
            .unwrap_or_else(|e| (0, vec![format!("Trash purge worker failed: {e}")], true));

        report.partial_errors.extend(file_errors);
        report.disk_deleted_files += deleted_count;

        // If any physical file failed to delete (e.g. Windows sharing violation), keep the asset
        // in Trash so it does not silently resurrect on the next folder scan.
        // If the drive vanished while files were being moved, "already gone" may just mean
        // "unplugged": keep the records so the photos aren't re-imported as new later.
        let root_check = root_path.clone();
        let still_there = tokio::task::spawn_blocking(move || root_check.is_dir())
            .await
            .unwrap_or(false);
        let physical_failed = physical_failed || !still_there;
        if physical_failed {
            if deleted_count == 0 {
                // Nothing moved: give the photo back to Trash so it can be restored as usual.
                let aid = candidate.asset_id.clone();
                let _ = db
                    .write_bookkeeping(move |conn| repo::assets::release_purge_claim(conn, &aid))
                    .await;
            } else {
                // Some files already went to the Recycle Bin: mark it so Restore can't bring
                // back a photo with missing files, while a later Empty Trash can finish it.
                let aid = candidate.asset_id.clone();
                let _ = db
                    .write_bookkeeping(move |conn| repo::assets::mark_purge_partial(conn, &aid))
                    .await;
                report.partial_errors.push(format!(
                    "Photo {} was only partly moved to {SYSTEM_TRASH}; it stays in Trash",
                    candidate.asset_id
                ));
            }
            continue;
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

        let aid = candidate.asset_id.clone();
        let faces_idx = ai.map(|a| Arc::clone(a.faces_index()));
        let now_ms = Utc::now().timestamp_millis();
        let (purged, artifacts) = db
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
            .await?;

        if purged {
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

/// Purges all trashed assets older than `retention_days` days using `purge_assets_inner`.
pub async fn run_trash_retention_sweep(
    db: &DbHandle,
    thumbs_dir: &Path,
    cache_dir: &Path,
    cache_mgr: &CacheManager,
    ai: Option<&Arc<AiCoordinator>>,
    retention_days: i64,
) -> Result<PurgeReport, AppError> {
    let cutoff_ms =
        Utc::now().timestamp_millis() - retention_days.max(0).saturating_mul(86_400_000);
    let expired_ids = db
        .read(move |conn| repo::assets::list_expired_trash(conn, cutoff_ms))
        .await?;

    if expired_ids.is_empty() {
        return Ok(PurgeReport::default());
    }

    purge_assets_inner(db, thumbs_dir, cache_dir, cache_mgr, ai, Some(&expired_ids)).await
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

                    if let Err(err) = run_trash_retention_sweep(
                        &state.db,
                        Path::new(&settings.thumbnails_dir),
                        Path::new(&settings.cache_dir),
                        &state.cache_mgr,
                        Some(&state.ai),
                        DEFAULT_RETENTION_DAYS,
                    )
                    .await
                    {
                        tracing::warn!(error = ?err, "trash retention sweep failed");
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
        let diff = (m - mtime_ms).abs();
        let off_hour = diff % 3_600_000;
        diff <= 2_000 || (diff <= 7_202_000 && (off_hour <= 2_000 || 3_600_000 - off_hour <= 2_000))
    };
    meta.len() == size && disk_mtime.is_some_and(same_time)
}

/// Library folders whose root contains, or sits inside, another library folder. `None` when the
/// folders can't be read (callers then keep files on disk).
async fn overlapping_folder_ids(db: &DbHandle) -> Option<HashSet<String>> {
    let folders = db
        .read(|conn| repo::folders::list_folders(conn, &truongphoto_core::RbacScope::AdminAll))
        .await
        .ok()?;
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
    Some(out)
}

/// What the system trash that emptied photos go to is called on this computer.
pub(crate) const SYSTEM_TRASH: &str = if cfg!(target_os = "macos") {
    "the Mac's Trash"
} else {
    "the Recycle Bin"
};

/// Moves `path` to the system Recycle Bin / Trash. Never deletes permanently: if the system
/// trash can't take the file, it stays where it is and the error is reported.
fn delete_physical_file(path: &Path) -> std::io::Result<bool> {
    // On Windows, strip \\?\ prefix for short paths so shell Recycle Bin (trash::delete) works.
    #[cfg(windows)]
    let trash_target: PathBuf = {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if stripped.len() < 260 && !stripped.starts_with("UNC\\") {
                PathBuf::from(stripped)
            } else {
                path.to_path_buf()
            }
        } else {
            path.to_path_buf()
        }
    };
    #[cfg(not(windows))]
    let trash_target: PathBuf = path.to_path_buf();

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
        match trash_ctx.delete(&trash_target) {
            Ok(()) => return Ok(true),
            Err(e) => {
                if !path.exists() {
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
