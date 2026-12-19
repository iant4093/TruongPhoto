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
use truongphoto_media::ThumbStats;

/// First pass waits for startup work (stack/EXIF backfill, watchers) to settle.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// How often to look for newly missing thumbnails once the backlog is done.
const IDLE_INTERVAL: Duration = Duration::from_secs(120);
const BATCH: usize = 16;
/// Favourites plus the newest photos get their 2048 px viewer preview built ahead of time, so
/// opening them never waits on decoding an original from a slow disk.
const PREVIEW_PREWARM_COUNT: usize = 400;
/// Average colours are read from existing 400 px thumbnails on the app drive: cheap, so larger.
const COLOUR_BATCH: usize = 1024;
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
        // Assets that failed in this process are not retried until the next app start.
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
            if idle_at_generation == Some(state.db.any_generation())
                && skipped_passes < UNCHANGED_RECHECK_PASSES
            {
                skipped_passes += 1;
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

/// Computes placeholders (average colour + ThumbHash) from existing thumbnails that lack one.
async fn colour_pass(
    state: &Arc<AppState>,
    pool: &Arc<rayon::ThreadPool>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let mut updated = 0usize;
    loop {
        if state.shutdown_token.is_cancelled() || should_pause(state) {
            return Ok(updated);
        }
        let fetch = COLOUR_BATCH + failed.len();
        let default_paths = state.default_paths.clone();
        let (rows, settings) = state
            .db
            .read(move |conn| {
                let rows = repo::assets::list_assets_missing_thumb_stats(conn, fetch)?;
                let settings = repo::settings::load_app_settings(conn, &default_paths)?;
                Ok((rows, settings))
            })
            .await?;
        let thumbs_dir = PathBuf::from(&settings.thumbnails_dir);
        let batch: Vec<(String, String)> = rows
            .into_iter()
            .filter(|(id, _)| !failed.contains(id))
            .take(COLOUR_BATCH)
            .collect();
        if batch.is_empty() {
            return Ok(updated);
        }
        let pool = Arc::clone(pool);
        let computed: Vec<(String, Option<ThumbStats>)> = tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            pool.install(|| {
                batch
                    .into_par_iter()
                    .map(|(id, rel)| {
                        let placeholder =
                            crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, &rel)
                                .and_then(|p| truongphoto_media::thumb_stats_from_file(&p));
                        (id, placeholder)
                    })
                    .collect()
            })
        })
        .await?;
        let mut writes = Vec::with_capacity(computed.len());
        for (id, placeholder) in computed {
            match placeholder {
                Some(stats) => writes.push((
                    id,
                    repo::assets::ThumbStatsRow {
                        avg_rgb: stats.avg_rgb,
                        thumbhash: stats.thumbhash,
                        sharpness: stats.sharpness,
                    },
                )),
                None => {
                    failed.insert(id);
                }
            }
        }
        updated += writes.len();
        if !writes.is_empty() {
            state
                .db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    for (id, stats) in &writes {
                        repo::assets::set_asset_thumb_stats(&tx, id, stats)?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
        }
    }
}

/// Builds missing viewer previews for favourites and the newest photos, one at a time.
async fn preview_prewarm_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let default_paths = state.default_paths.clone();
    let (ids, settings) = state
        .db
        .read(move |conn| {
            let ids = repo::insights::list_preview_prewarm_candidates(conn, PREVIEW_PREWARM_COUNT)?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((ids, settings))
        })
        .await?;
    let cache_dir = PathBuf::from(&settings.cache_dir);
    let mut built = 0usize;
    for id in ids {
        if state.shutdown_token.is_cancelled()
            || should_pause(state)
            || crate::ai::worker::is_analysing()
        {
            break;
        }
        if failed.contains(&id) {
            continue;
        }
        let preview = cache_dir
            .join("previews")
            .join(crate::routes::media::asset_prefix(&id))
            .join(format!("{id}.webp"));
        if preview.is_file() {
            continue;
        }
        match crate::routes::media::ensure_preview(
            state,
            RbacScope::AdminAll,
            false,
            &id,
            crate::routes::media::PREVIEW_EDGE,
        )
        .await
        {
            Ok(_) => built += 1,
            Err(err) => {
                tracing::debug!(asset_id = %id, error = ?err, "preview prewarm skipped asset");
                failed.insert(id);
            }
        }
    }
    Ok(built)
}

/// People shown on the People page by default (unnamed groups smaller than this sit behind
/// "Show small groups") get their avatar made ahead of time.
const AVATAR_PREWARM_MIN_FACES: u64 = 3;
const AVATAR_PREWARM_COUNT: usize = 3_000;

/// Builds missing avatar crops for the people on the People page, largest first, so the page
/// never waits on decoding originals from a slow disk.
async fn face_cover_prewarm_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let default_paths = state.default_paths.clone();
    let (people, settings) = state
        .db
        .read(move |conn| {
            let people = repo::people::list_people_filtered(conn, &RbacScope::AdminAll, false)?;
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((people, settings))
        })
        .await?;
    let faces_dir = PathBuf::from(&settings.cache_dir).join("faces");
    let mut covers: Vec<(u64, String)> = people
        .into_iter()
        .filter(|p| p.name.is_some() || p.face_count >= AVATAR_PREWARM_MIN_FACES)
        .filter_map(|p| Some((p.face_count, p.cover_face_id?)))
        .collect();
    covers.sort_by(|a, b| b.0.cmp(&a.0));
    covers.truncate(AVATAR_PREWARM_COUNT);
    let mut built = 0usize;
    for (_, face_id) in covers {
        if state.shutdown_token.is_cancelled()
            || should_pause(state)
            || crate::ai::worker::is_analysing()
        {
            break;
        }
        if failed.contains(&face_id) {
            continue;
        }
        let cached = faces_dir
            .join(&face_id[..face_id.len().min(2)])
            .join(format!("{face_id}.webp"));
        if cached.is_file() {
            continue;
        }
        match crate::routes::people::face_thumb_bytes(state, RbacScope::AdminAll, &face_id).await {
            Ok(_) => built += 1,
            Err(err) => {
                tracing::debug!(face_id = %face_id, error = ?err, "avatar prewarm skipped face");
                failed.insert(face_id);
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
    if power.sleeping || power.on_battery {
        return true;
    }
    let throttle = state.throttle_rx.borrow();
    throttle.active
        && matches!(
            throttle.reason.as_deref(),
            Some("high_cpu") | Some("fullscreen")
        )
}

async fn backfill_pass(
    state: &Arc<AppState>,
    failed: &mut HashSet<String>,
) -> anyhow::Result<usize> {
    let mut generated = 0usize;
    loop {
        if state.shutdown_token.is_cancelled() || should_pause(state) {
            return Ok(generated);
        }
        let fetch = BATCH + failed.len();
        let default_paths = state.default_paths.clone();
        let (ids, settings) = state
            .db
            .read(move |conn| {
                let ids = repo::assets::list_assets_missing_thumbnails(conn, fetch)?;
                let settings = repo::settings::load_app_settings(conn, &default_paths)?;
                Ok((ids, settings))
            })
            .await?;
        let thumbs_dir = PathBuf::from(&settings.thumbnails_dir);
        let batch: Vec<String> = ids
            .into_iter()
            .filter(|id| !failed.contains(id))
            .take(BATCH)
            .collect();
        if batch.is_empty() {
            return Ok(generated);
        }

        for asset_id in batch {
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
                failed.insert(asset_id);
                continue;
            };
            // Same lock as the thumbnail request: never decode a photo twice at once, and skip
            // it if a request made the thumbnail while this waited.
            let _guard = state
                .cache_mgr
                .singleflight_lock(&format!("thumb:{asset_id}"))
                .await;
            let aid = asset_id.clone();
            let made_meanwhile = state
                .db
                .read(move |conn| {
                    repo::assets::get_asset_with_files(conn, &RbacScope::AdminAll, &aid)
                })
                .await?
                .and_then(|(s, ..)| s.thumb_rel_path)
                .and_then(|rel| crate::ingest::cache_mgr::safe_join_relative(&thumbs_dir, &rel))
                .is_some_and(|p| p.is_file());
            if made_meanwhile {
                continue;
            }
            match crate::routes::media::generate_missing_thumb(
                state,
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
                    failed.insert(asset_id);
                }
            }
        }
    }
}
