//! Background generation of thumbnails that are missing (e.g. files that failed with an older
//! build, such as Canon CR2s or videos before ffmpeg was bundled), so scrolling the timeline
//! never waits on a 20-50 MB decode from a spinning disk.

use crate::state::AppState;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use truongphoto_core::RbacScope;
use truongphoto_db::repo;
use truongphoto_db::repo::assets::{ThumbnailCandidate, ThumbnailTask};

/// First pass waits for startup work (stack/EXIF backfill, watchers) to settle.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// How often to look for newly missing thumbnails once the backlog is done.
const IDLE_INTERVAL: Duration = Duration::from_secs(120);
const BATCH: usize = 128;
/// Favourites plus the newest photos get their 2048 px viewer preview built ahead of time, so
/// opening them never waits on decoding an original from a slow disk.
const PREVIEW_PREWARM_COUNT: usize = 400;
/// Average colours are read from existing 400 px thumbnails on the app drive: cheap, so larger.
const COLOUR_BATCH: usize = 512;
/// While the library is unchanged an idle pass would find nothing, so it is skipped; one still
/// runs this often in case cached previews were cleared on disk.
const UNCHANGED_RECHECK_PASSES: u32 = 15;

/// Spawns the low-priority thumbnail backfill loop. Generates one thumbnail at a time, so
/// on-demand requests for tiles on screen always get a decode slot first.
pub fn spawn_thumbnail_backfill(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::select! {
            _ = state.shutdown_token.cancelled() => return,
            _ = tokio::time::sleep(STARTUP_DELAY) => {}
        }
        // Back off temporarily on unavailable files. The cursor always advances,
        // so even a large damaged folder cannot starve later photos.
        let mut last_retry = std::time::Instant::now();
        let mut failed: HashSet<String> = HashSet::new();
        let mut colour_failed: HashSet<String> = HashSet::new();
        let mut preview_failed: HashSet<String> = HashSet::new();
        let mut face_failed: HashSet<String> = HashSet::new();
        // A small dedicated pool (a quarter of the cores, at most 4) so the one-time colour
        // backfill never noticeably slows timeline loading or AI analysis.
        let colour_threads =
            (std::thread::available_parallelism().map_or(4, |n| n.get()) / 4).clamp(1, 4);
        let colour_pool = match rayon::ThreadPoolBuilder::new()
            .num_threads(colour_threads)
            .thread_name(|i| format!("tp-colour-{i}"))
            .start_handler(|_| truongphoto_core::process::make_current_thread_background())
            .build()
        {
            Ok(pool) => Arc::new(pool),
            Err(err) => {
                tracing::warn!(error = %err, "could not start placeholder colour pool");
                return;
            }
        };
        // Whether this library's thumbnails folder was already cleared of unused thumbnails.
        let mut swept = state
            .db
            .read(|conn| repo::settings::get_setting::<bool>(conn, UNUSED_THUMBS_SWEPT_KEY))
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
        // Library generation at the end of the last pass that found nothing to do.
        let mut idle_at_generation: Option<u64> = None;
        let mut skipped_passes = 0u32;
        loop {
            if last_retry.elapsed() >= IDLE_INTERVAL * (UNCHANGED_RECHECK_PASSES + 1) {
                failed.clear();
                colour_failed.clear();
                preview_failed.clear();
                face_failed.clear();
                idle_at_generation = None;
                last_retry = std::time::Instant::now();
            }
            if should_pause(&state)
                || (idle_at_generation == Some(state.db.any_generation())
                    && skipped_passes < UNCHANGED_RECHECK_PASSES)
            {
                skipped_passes = skipped_passes.saturating_add(1);
                tokio::select! {
                    _ = state.shutdown_token.cancelled() => return,
                    _ = tokio::time::sleep(IDLE_INTERVAL) => {}
                }
                continue;
            }
            skipped_passes = 0;
            let generation_before = state.db.any_generation();
            let mut found_work = false;
            match colour_pass(&state, &colour_pool, &mut colour_failed).await {
                Ok(n) if n > 0 => {
                    found_work = true;
                    tracing::info!(n, "placeholder colour backfill pass finished");
                }
                Ok(_) => {}
                Err(err) => {
                    found_work = true;
                    tracing::warn!(error = %err, "placeholder colour backfill failed");
                }
            }
            match backfill_pass(&state, &mut failed).await {
                Ok(generated) if generated > 0 => {
                    found_work = true;
                    tracing::info!(generated, "background thumbnail backfill pass finished");
                }
                Ok(_) => {}
                Err(err) => {
                    found_work = true;
                    tracing::warn!(error = %err, "background thumbnail backfill failed");
                }
            }
            match preview_prewarm_pass(&state, &mut preview_failed).await {
                Ok(n) if n > 0 => {
                    found_work = true;
                    tracing::info!(n, "viewer previews prepared in the background");
                }
                Ok(_) => {}
                Err(err) => {
                    found_work = true;
                    tracing::warn!(error = %err, "preview prewarm failed");
                }
            }
            match face_cover_prewarm_pass(&state, &mut face_failed).await {
                Ok(n) if n > 0 => {
                    found_work = true;
                    tracing::info!(n, "people avatars prepared in the background");
                }
                Ok(_) => {}
                Err(err) => {
                    found_work = true;
                    tracing::warn!(error = %err, "people avatar prewarm failed");
                }
            }
            // A paused pass may have stopped early, so only a complete empty pass counts.
            let complete = !found_work
                && !should_pause(&state)
                && state.db.any_generation() == generation_before;
            idle_at_generation = complete.then_some(generation_before);
            if complete && !swept {
                // Once, when nothing else is waiting (it reads the whole thumbnails folder).
                swept = true;
                match sweep_unused_thumbnails(&state).await {
                    Ok(removed) => {
                        if removed > 0 {
                            tracing::info!(removed, "deleted thumbnails no photo uses");
                        }
                        let _ = state
                            .db
                            .write_bookkeeping(|conn| {
                                repo::settings::set_setting(conn, UNUSED_THUMBS_SWEPT_KEY, &true)
                            })
                            .await;
                    }
                    Err(err) => tracing::warn!(error = %err, "unused thumbnail sweep failed"),
                }
            }
            tokio::select! {
                _ = state.shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(IDLE_INTERVAL) => {}
            }
        }
    })
}

// Keep a fixed number of failures per kind between retries. Missing paths
// and detached drives must not leave unbounded lists of IDs in memory.
fn remember_failure(failed: &mut HashSet<String>, id: String) {
    if failed.len() < 2048 {
        failed.insert(id);
    }
}

async fn next_batch(
    state: &AppState,
    task: ThumbnailTask,
    cursor: &mut Option<(i64, String)>,
    limit: usize,
) -> anyhow::Result<(Vec<ThumbnailCandidate>, PathBuf)> {
    let after = cursor.take();
    let default_paths = state.default_paths.clone();
    let (rows, dir) = state
        .db
        .read(move |conn| {
            let rows = repo::assets::pending_thumbnails(conn, task, after.as_ref(), limit)?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((rows, PathBuf::from(settings.thumbnails_dir)))
        })
        .await?;
    *cursor = rows.last().map(|row| (row.capture_at_ms, row.id.clone()));
    Ok((rows, dir))
}

/// Computes placeholders (average colour + ThumbHash) from existing thumbnails that lack one.
async fn colour_pass(
    state: &Arc<AppState>,
    pool: &Arc<rayon::ThreadPool>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let mut cursor = None;
    enum Measurement {
        Score(f32),
        Full(truongphoto_media::ThumbStats),
    }
    let mut updated = 0usize;
    loop {
        if state.shutdown_token.is_cancelled() || should_pause(state) {
            return Ok(updated);
        }
        let (batch, thumbs_dir) =
            next_batch(state, ThumbnailTask::Statistics, &mut cursor, COLOUR_BATCH).await?;
        if batch.is_empty() {
            return Ok(updated);
        }
        let batch: Vec<_> = batch
            .into_iter()
            .filter(|row| !failed.contains(&row.id))
            .collect();
        if batch.is_empty() {
            continue;
        }
        let pool = Arc::clone(pool);
        let work = Arc::clone(state);
        let computed = tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            pool.install(|| {
                batch
                    .into_par_iter()
                    .filter_map(|row| {
                        if work.shutdown_token.is_cancelled() || should_pause(&work) {
                            return None;
                        }
                        let rel = row.thumb_rel_path?;
                        let value = crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, &rel)
                            .and_then(|p| {
                                if row.needs_placeholder {
                                    truongphoto_media::thumb_stats_from_file(&p)
                                        .map(Measurement::Full)
                                } else {
                                    truongphoto_media::thumb_sharpness_from_file(&p)
                                        .map(Measurement::Score)
                                }
                            });
                        Some((row.id, rel, value))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .await?;
        let mut writes = Vec::new();
        let mut scores = Vec::new();
        for (id, rel, value) in computed {
            match value {
                Some(Measurement::Score(score)) => scores.push((id, rel, score)),
                Some(Measurement::Full(stats)) => writes.push((
                    id,
                    rel,
                    repo::assets::ThumbStatsRow {
                        avg_rgb: stats.avg_rgb,
                        thumbhash: stats.thumbhash,
                        sharpness: stats.sharpness,
                    },
                )),
                None => remember_failure(failed, id),
            }
        }
        updated += writes.len() + scores.len();
        if !scores.is_empty() {
            state
                .db
                .write_batched_analysis(move |tx| {
                    for (id, rel, score) in scores {
                        repo::assets::fill_sharpness(tx, &id, &rel, score)?;
                    }
                    Ok(())
                })
                .await?;
        }
        if !writes.is_empty() {
            state
                .db
                .write_thumbnails(move |conn| {
                    let tx = conn.transaction()?;
                    for (id, rel, stats) in &writes {
                        repo::assets::set_asset_thumb_stats_for_thumb(&tx, id, stats, rel)?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
        }
    }
}

fn prewarm_paused(state: &AppState) -> bool {
    state.shutdown_token.is_cancelled() || should_pause(state) || crate::ai::worker::is_analysing()
}

/// Builds missing viewer previews for favourites and the newest photos, one at a time.
async fn preview_prewarm_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    if prewarm_paused(state) {
        return Ok(0);
    }
    let default_paths = state.default_paths.clone();
    let candidates = state.db.read(move |conn| {
        let ids = repo::insights::list_preview_prewarm_candidates(conn, PREVIEW_PREWARM_COUNT)?;
        let settings = repo::settings::load_app_settings(conn, &default_paths)?;
        Ok((ids, settings))
    });
    let Some(result) = state.resources.background_read(epoch, candidates).await else {
        return Ok(0);
    };
    let (ids, settings) = result?;
    let cache_dir = PathBuf::from(&settings.cache_dir);
    let mut built = 0usize;
    for (id, revision) in ids {
        if prewarm_paused(state) {
            break;
        }
        if failed.contains(&id) {
            continue;
        }
        let preview = cache_dir
            .join("previews")
            .join(crate::routes::media::asset_prefix(&id))
            .join(crate::routes::media::preview_name(&id, revision));
        if tokio::fs::metadata(&preview)
            .await
            .is_ok_and(|m| m.is_file())
        {
            continue;
        }
        match crate::routes::media::ensure_preview(
            state,
            RbacScope::AdminAll,
            false,
            &id,
            crate::routes::media::PREVIEW_EDGE,
            false,
        )
        .await
        {
            Ok(_) => built += 1,
            Err(err) => {
                tracing::debug!(asset_id = %id, error = ?err, "preview prewarm skipped asset");
                remember_failure(failed, id);
            }
        }
    }
    Ok(built)
}

/// Prepare the first page people actually see. Do not materialize every
/// profile or decode thousands of original photos for hidden burst groups.
const AVATAR_PREWARM_COUNT: usize = 100;

async fn face_cover_prewarm_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    if prewarm_paused(state) {
        return Ok(0);
    }
    let candidates = crate::routes::insights::ordered_people_page(
        state,
        RbacScope::AdminAll,
        "people".into(),
        String::new(),
        AVATAR_PREWARM_COUNT,
        None,
    );
    let Some(result) = state.resources.background_read(epoch, candidates).await else {
        return Ok(0);
    };
    let page = result.map_err(|err| anyhow::anyhow!("could not read People page: {err:?}"))?;
    let default_paths = state.default_paths.clone();
    let settings = state
        .db
        .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
        .await?;
    let faces_dir = PathBuf::from(settings.cache_dir).join("faces");
    let mut built = 0usize;
    for face_id in page.items.into_iter().filter_map(|p| p.cover_face_id) {
        if prewarm_paused(state) {
            break;
        }
        if failed.contains(&face_id) {
            continue;
        }
        let cached = faces_dir
            .join(&face_id[..face_id.len().min(2)])
            .join(format!("{face_id}.webp"));
        if tokio::fs::metadata(&cached)
            .await
            .is_ok_and(|m| m.is_file())
        {
            continue;
        }
        match crate::routes::people::face_thumb_bytes(state, RbacScope::AdminAll, &face_id).await {
            Ok(_) => built += 1,
            Err(err) => {
                tracing::debug!(face_id = %face_id, error = ?err, "avatar prewarm skipped face");
                remember_failure(failed, face_id);
            }
        }
    }
    Ok(built)
}

/// Set once the thumbnails folder was cleared of thumbnails left by earlier versions.
const UNUSED_THUMBS_SWEPT_KEY: &str = "unused_thumbnails_swept";
/// A thumbnail this new may still be on its way into the library.
const UNUSED_THUMB_MIN_AGE: Duration = Duration::from_secs(60 * 60);

/// Deletes thumbnails no photo uses (left by earlier versions when a Live Photo video or RAW
/// joined its still, or an edit replaced a photo). Only `xx/yy/*.webp` files older than an hour
/// that no photo record names are removed; a photo whose thumbnail is missing gets a new one
/// when shown, so nothing can be lost.
async fn sweep_unused_thumbnails(state: &Arc<AppState>) -> anyhow::Result<usize> {
    let default_paths = state.default_paths.clone();
    // Read before the folder is walked: a thumbnail made after this read is too new to delete.
    let (used, settings) = state
        .db
        .read(move |conn| {
            let mut stmt =
                conn.prepare("SELECT thumb_rel_path FROM assets WHERE thumb_rel_path IS NOT NULL")?;
            let used = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<HashSet<_>, _>>()?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((used, settings))
        })
        .await?;
    let thumbs_dir = PathBuf::from(settings.thumbnails_dir);
    let removed = tokio::task::spawn_blocking(move || {
        let _background = truongphoto_core::process::background_priority();
        let now = std::time::SystemTime::now();
        let two_chars = |entry: &std::fs::DirEntry| {
            entry.file_type().is_ok_and(|t| t.is_dir())
                && entry.file_name().to_str().is_some_and(|n| n.len() == 2)
        };
        let mut removed = 0usize;
        let Ok(level0) = std::fs::read_dir(&thumbs_dir) else {
            return 0;
        };
        for d0 in level0.flatten().filter(two_chars) {
            let Ok(level1) = std::fs::read_dir(d0.path()) else {
                continue;
            };
            for d1 in level1.flatten().filter(two_chars) {
                let Ok(files) = std::fs::read_dir(d1.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    let name = file.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    if !name.ends_with(".webp") {
                        continue;
                    }
                    let rel = format!(
                        "{}/{}/{name}",
                        d0.file_name().to_string_lossy(),
                        d1.file_name().to_string_lossy()
                    );
                    if used.contains(&rel) {
                        continue;
                    }
                    let old_enough = file
                        .metadata()
                        .ok()
                        .filter(std::fs::Metadata::is_file)
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| now.duration_since(t).ok())
                        .is_some_and(|age| age >= UNUSED_THUMB_MIN_AGE);
                    if old_enough && std::fs::remove_file(file.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        removed
    })
    .await?;
    Ok(removed)
}

/// This catch-up work can wait: it pauses on battery, while asleep, and while the computer is
/// busy (high CPU, or a full-screen game or video).
fn should_pause(state: &AppState) -> bool {
    let power = *state.power_rx.borrow();
    state.resources.constrained()
        || state.resources.busy()
        || state.throttle_rx.borrow().active
        || power.sleeping
        || power.on_battery
}

async fn backfill_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let mut cursor = None;
    let mut generated = 0usize;
    loop {
        if state.shutdown_token.is_cancelled() || should_pause(state) {
            return Ok(generated);
        }
        let (batch, thumbs_dir) =
            next_batch(state, ThumbnailTask::Generate, &mut cursor, BATCH).await?;
        if batch.is_empty() {
            return Ok(generated);
        }

        for row in batch {
            if state.shutdown_token.is_cancelled() || should_pause(state) {
                return Ok(generated);
            }
            let asset_id = row.id;
            if failed.contains(&asset_id) {
                continue;
            }
            // Read once under the same lock as an on-demand request. A competing
            // request or rescan might already have made or replaced the thumbnail.
            let guard = state
                .cache_mgr
                .singleflight_lock(&format!("thumb:{asset_id}"))
                .await;
            if state.shutdown_token.is_cancelled() || should_pause(state) {
                return Ok(generated);
            }
            let aid = asset_id.clone();
            let asset = state
                .db
                .read(move |conn| {
                    repo::assets::get_asset_with_files(conn, &RbacScope::AdminAll, &aid)
                })
                .await?;
            let Some((summary, files, folder, _)) = asset else {
                continue;
            };
            if folder.is_offline {
                continue;
            }
            if summary.thumb_ready {
                if let Some(path) = summary
                    .thumb_rel_path
                    .as_ref()
                    .and_then(|rel| crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, rel))
                {
                    if tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file()) {
                        continue;
                    }
                }
            }
            match crate::routes::media::generate_missing_thumb(
                state,
                guard,
                &asset_id,
                &summary,
                &files,
                &folder,
                &thumbs_dir,
            )
            .await
            {
                Ok(_) => generated += 1,
                Err(err) => {
                    tracing::debug!(asset_id = %asset_id, error = ?err, "thumbnail backfill skipped asset");
                    remember_failure(failed, asset_id);
                }
            }
        }
    }
}
