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

/// First pass waits for startup work (stack/EXIF backfill, watchers) to settle.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// How often to look for newly missing thumbnails once the backlog is done.
const IDLE_INTERVAL: Duration = Duration::from_secs(120);
const BATCH: usize = 16;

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
        loop {
            match backfill_pass(&state, &mut failed).await {
                Ok(generated) if generated > 0 => {
                    tracing::info!(generated, "background thumbnail backfill pass finished");
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "background thumbnail backfill failed"),
            }
            tokio::select! {
                _ = state.shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(IDLE_INTERVAL) => {}
            }
        }
    })
}

fn should_pause(state: &AppState) -> bool {
    let power = *state.power_rx.borrow();
    power.sleeping || power.on_battery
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
