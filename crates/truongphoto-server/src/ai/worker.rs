use super::coordinator::VisionRequeue;
use crate::error::AppError;
use crate::ingest::cache_mgr::safe_join_no_symlinks;
use crate::state::AppState;
use chrono::Utc;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use truongphoto_ai::{
    clustering::{cluster_faces_in_place_until, match_with_limits, FaceMatch},
    decode_centroid_le, encode_centroid_le,
    keyframes::stream_video_keyframes_cancellable,
    l2_normalize, AiError, DetectedFace, FrameStream, OcrResult, SampledKeyframe,
    DEFAULT_CW_SIM_THRESHOLD, MAX_AUTO_TAGS, MIN_SEED_FACE_QUALITY,
};
use truongphoto_core::{
    AiTier, AssetFileView, AssetKind, ClusterFacesResponse, FolderRecord, JobStatus, OcrQuality,
    RbacScope, WsServerEvent,
};
use truongphoto_db::repo::{
    self,
    analysis::{AnalysisSource, Engines},
};
use truongphoto_media::decode::{decode_image_max_edge, decode_image_to_srgb};
use truongphoto_media::video::video_capabilities;
use uuid::Uuid;

const CW_SEED: u64 = 0x5452_554f_4e47_3230;
/// Count two boxes covering the same face once, even if a new detector
/// includes a different amount of forehead or chin.
fn same_detection([x, y, w, h]: [f64; 4], [a, b, c, d]: [f64; 4]) -> bool {
    let width = ((x + w).min(a + c) - x.max(a)).max(0.0);
    let height = ((y + h).min(b + d) - y.max(b)).max(0.0);
    let overlap = width * height;
    overlap > 0.0
        && (overlap >= 0.45 * (w * h + c * d - overlap) || overlap >= 0.8 * (w * h).min(c * d))
}

/// Let each stack or camera burst contribute just its best face to the
/// initial profile. All good matches can still be assigned to the person.
/// The input is ordered best first, with one detection per photo.
fn independent_samples<'a>(faces: &[&'a repo::ai::PendingFace]) -> Vec<&'a repo::ai::PendingFace> {
    repo::people::independent_sightings(faces.iter().map(|f| &f.sighting))
        .into_iter()
        .map(|i| faces[i])
        .collect()
}

#[test]
fn strongest_independent_sightings_seed_new_profiles() {
    let sample = |vid, stack: &str, captured, camera: &str, quality| repo::ai::PendingFace {
        vid,
        id: format!("f{vid}"),
        asset: format!("a{vid}"),
        sighting: repo::people::FaceSighting {
            file: format!("file-{vid}").into(),
            companion: None,
            stack: Some(stack.into()),
            captured,
            camera: Some(camera.into()),
        },
        quality,
    };
    let faces = [
        sample(1, "raw+jpg", 5000, "phone", 0.94),
        sample(2, "raw+jpg", 5000, "phone", 0.9),
        sample(3, "other", 5001, "camera", 0.85),
        sample(4, "first", 3000, "phone", 0.82),
        sample(5, "last", 7000, "phone", 0.8),
        sample(6, "next", 10000, "phone", 0.75),
    ];
    let refs: Vec<_> = faces.iter().collect();
    let chosen = independent_samples(&refs);
    assert_eq!(
        chosen.iter().map(|f| f.vid).collect::<Vec<_>>(),
        vec![1, 3, 6]
    );
}

/// While photos are being analysed, people are re-checked for automatic merges at most this
/// often. A separate bounded CPU pool handles comparisons.
const AUTO_MERGE_MIN_INTERVAL: Duration = Duration::from_secs(300);

/// Runs the automatic people merge if new groups appeared and it hasn't run recently (or
/// `force` is set and new groups are waiting).
pub(crate) async fn maybe_auto_merge_people(
    state: &Arc<AppState>,
    new_groups: bool,
    force: bool,
) -> u64 {
    if !state.resources.policy.read().auto_merge || state.resources.constrained() {
        return 0;
    }
    let due = {
        let mut guard = state.ai.auto_merge.lock();
        guard.1 |= new_groups;
        let recent = guard
            .0
            .is_some_and(|at| at.elapsed() < AUTO_MERGE_MIN_INTERVAL);
        let due = guard.1 && (force || !recent);
        if due {
            *guard = (Some(std::time::Instant::now()), false);
        }
        due
    };
    if !due {
        return 0;
    }
    crate::routes::insights::auto_merge_people(state)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, "automatic people merge failed");
            0
        })
}

/// Set while the background worker is analysing photos, so optional disk-heavy work (preview
/// and avatar preparation) can wait instead of competing for a spinning disk.
static ANALYSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether photos are being analysed right now.
pub(crate) fn is_analysing() -> bool {
    ANALYSING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Delay before the once-per-start people merge, so it doesn't slow down opening the app.
const STARTUP_PEOPLE_MERGE_DELAY: Duration = Duration::from_secs(20);
const STAGE2_FALLBACK_POLL: Duration = Duration::from_secs(15);
const ORT_EVICT_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

async fn resolve_source_path_async(folder: &FolderRecord, file: &AssetFileView) -> Option<PathBuf> {
    let (folder, file) = (folder.clone(), file.clone());
    tokio::task::spawn_blocking(move || {
        let _priority = truongphoto_core::process::background_priority();
        resolve_source_path(&folder, &file)
    })
    .await
    .ok()
    .flatten()
}

fn file_is_readable(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut buf))
        .is_ok_and(|n| n > 0)
}

/// Only count repeated failures to decode the same readable file. An unplugged
/// drive, a cancelled job or a temporarily unavailable engine must be retryable.
async fn note_decode_failure(
    state: &AppState,
    asset_id: &str,
    source: &AnalysisSource,
    path: PathBuf,
) {
    let readable = tokio::task::spawn_blocking(move || {
        let _priority = truongphoto_core::process::background_priority();
        file_is_readable(&path)
    })
    .await
    .unwrap_or(false);
    if !readable {
        state.ai.record_unreachable(asset_id);
        return;
    }
    if state.ai.record_decode_failure(asset_id) < super::coordinator::DECODE_GIVE_UP_FAILURES {
        return;
    }
    let id = asset_id.to_string();
    let source = source.clone();
    let result = state
        .db
        .write(move |db| {
            if source.still_current(db, &id)? {
                repo::ai::mark_asset_ai_skipped(db, &id, Utc::now().timestamp_millis())?;
            }
            Ok(())
        })
        .await;
    match result {
        Ok(()) => state.ai.clear_decode_failure(asset_id),
        Err(err) => tracing::warn!(asset_id, error = %err, "failed to mark photo as skipped"),
    }
}

fn resolve_source_path(folder: &FolderRecord, file: &AssetFileView) -> Option<PathBuf> {
    if folder.is_offline || file.is_missing {
        return None;
    }
    let full = safe_join_no_symlinks(Path::new(&folder.root_path), &file.rel_path)?;
    if full.is_file() {
        Some(full)
    } else {
        None
    }
}

fn is_unavailable_engine_err(err: &AiError) -> bool {
    matches!(err, AiError::ModelNotInstalled(_) | AiError::Ort(_))
}

fn parse_showinfo_pts_ms(stderr: &str) -> Vec<i64> {
    let mut timestamps = Vec::new();
    for line in stderr.lines() {
        if !line.contains("showinfo") {
            continue;
        }
        if let Some(idx) = line.find("pts_time:") {
            let rest = &line[idx + "pts_time:".len()..];
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-');
            if let Ok(secs) = token.parse::<f64>() {
                if secs.is_finite() && secs >= 0.0 {
                    timestamps.push((secs * 1000.0).round() as i64);
                }
            }
        }
    }
    timestamps
}

fn sample_video_keyframes_fps_mode(
    video_path: &Path,
    max_frames: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<FrameStream, String> {
    if max_frames == 0 {
        return Ok(Box::new(std::iter::empty()));
    }
    let Some(ffmpeg) = video_capabilities().ffmpeg_path.clone() else {
        return Err("ffmpeg binary not found".to_string());
    };
    let tmp_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let pattern = tmp_dir.path().join("kf_%03d.jpg");

    let mut cmd = std::process::Command::new(&ffmpeg);
    truongphoto_media::video::hide_console_window(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "info", "-threads", "2", "-filter_threads", "1", "-i"])
        .arg(video_path)
        .args([
            "-vf",
            "select='if(isnan(prev_selected_t),1,gt(scene,0.3)*gte(t-prev_selected_t,5)+gte(t-prev_selected_t,30))',scale=w='min(1600,iw)':h='min(1600,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,showinfo",
            "-fps_mode",
            "vfr",
            "-frames:v",
        ])
        .arg(max_frames.to_string())
        .arg(&pattern);
    let output = truongphoto_core::process::run_command_cancellable(
        &mut cmd,
        Duration::from_secs(300),
        cancelled,
    )
    .map_err(|e| e.to_string())?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }

    let mut frame_paths: Vec<PathBuf> = std::fs::read_dir(tmp_dir.path())
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jpg"))
        .collect();
    frame_paths.sort();

    if frame_paths.is_empty() {
        return Ok(Box::new(std::iter::empty()));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut pts_ms = parse_showinfo_pts_ms(&stderr);
    if pts_ms.len() > frame_paths.len() {
        pts_ms.truncate(frame_paths.len());
    }
    if pts_ms.len() != frame_paths.len() {
        let n = frame_paths.len();
        pts_ms = (0..n).map(|i| (i as i64) * 5_000).collect();
    }

    Ok(Box::new(frame_paths.into_iter().zip(pts_ms).map(
        move |(path, timestamp_ms)| {
            let _guard = &tmp_dir;
            let image = decode_image_to_srgb(&path).map_err(|e| AiError::Image(e.to_string()))?;
            Ok(SampledKeyframe {
                timestamp_ms,
                image,
            })
        },
    )))
}

fn downscale_max_side(img: image::RgbImage, limit: u32) -> image::RgbImage {
    let max_side = img.width().max(img.height());
    if max_side > limit {
        let scale = (limit as f32) / (max_side as f32);
        let new_w = ((img.width() as f32 * scale).round() as u32).max(1);
        let new_h = ((img.height() as f32 * scale).round() as u32).max(1);
        image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Triangle)
    } else {
        img
    }
}

fn cached_preview_path(cache_dir: &Path, asset_id: &str, revision: i64) -> Option<PathBuf> {
    if asset_id.len() < 2 {
        return None;
    }
    let p0 = &asset_id[..2];
    let candidate = cache_dir
        .join("previews")
        .join(p0)
        .join(crate::routes::media::preview_name(asset_id, revision));
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn decode_frames_for_asset(
    kind: AssetKind,
    src_path: &Path,
    preview_path: Option<&Path>,
    video_max_frames: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<FrameStream, String> {
    if kind == AssetKind::Video {
        let limit = video_max_frames.min(120);
        // Keep the first frame for face/OCR, stream the rest to the vision backend.
        for attempt in 0..2 {
            if cancelled() {
                return Err("Paused".into());
            }
            let stream = if attempt == 0 {
                stream_video_keyframes_cancellable(src_path, limit, cancelled).ok()
            } else {
                sample_video_keyframes_fps_mode(src_path, limit, cancelled).ok()
            };
            if let Some(mut stream) = stream {
                if let Some(Ok(first)) = stream.next() {
                    return Ok(Box::new(std::iter::once(Ok(first)).chain(stream)));
                }
            }
        }
        if cancelled() {
            return Err("Paused".into());
        }
        let poster = downscale_max_side(
            decode_image_to_srgb(src_path).map_err(|e| e.to_string())?,
            1600,
        );
        return Ok(Box::new(std::iter::once(Ok(SampledKeyframe {
            timestamp_ms: 0,
            image: poster,
        }))));
    }

    // Prefer an already-cached 2048px preview; otherwise decode at the 1600px working size
    // (embedded RAW previews from the file head, fast area reduction for large JPEGs).
    let img = match preview_path.and_then(|p| decode_image_to_srgb(p).ok()) {
        Some(cached) => downscale_max_side(cached, 1600),
        None => {
            decode_image_max_edge(src_path, 1600)
                .map_err(|e| e.to_string())?
                .0
        }
    };
    Ok(Box::new(std::iter::once(Ok(SampledKeyframe {
        timestamp_ms: 0,
        image: img,
    }))))
}

fn merge_zero_shot_tags(candidates: Vec<(String, f32)>) -> Vec<(String, f64)> {
    let mut best: HashMap<String, f32> = HashMap::new();
    for (tag, score) in candidates {
        best.entry(tag)
            .and_modify(|cur| {
                if score > *cur {
                    *cur = score;
                }
            })
            .or_insert(score);
    }
    let mut sorted: Vec<(String, f64)> = best.into_iter().map(|(t, s)| (t, f64::from(s))).collect();
    sorted.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sorted.truncate(MAX_AUTO_TAGS);
    sorted
}

struct InferredAssetData {
    vision_vecs: Vec<(i64, Vec<f32>)>,
    vision_ok: bool,
    faces_engine_ok: bool,
    ocr_engine_ok: bool,
    /// OCR ran to completion with the current model (even if it found no text).
    ocr_completed: bool,
    tags: Vec<(String, f64)>,
    faces: Vec<DetectedFace>,
    /// Clustering quality per detected face (same order as `faces`).
    face_qualities: Vec<f32>,
    ocr: Option<OcrResult>,
}

fn fullscreen_active(state: &AppState) -> bool {
    let throttle = state.throttle_rx.borrow();
    throttle.active && throttle.reason.as_deref() == Some("fullscreen")
}

fn is_paused_by_power_or_throttle(state: &AppState) -> bool {
    if state.resources.constrained() || state.resources.busy() || state.power_rx.borrow().sleeping {
        return true;
    }
    let throttle = state.throttle_rx.borrow();
    throttle.active
        && (matches!(
            throttle.reason.as_deref(),
            Some("sleep") | Some("battery") | Some("fullscreen")
        ) || (throttle.reason.as_deref() == Some("high_cpu")
            && state.resources.policy.read().mode == super::resources::Mode::Balanced))
}

pub(crate) fn analysis_interrupted(state: &AppState, epoch: u64) -> bool {
    state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        != epoch
        || state.shutdown_token.is_cancelled()
        || is_paused_by_power_or_throttle(state)
}

async fn backoff_if_high_cpu(state: &AppState) -> bool {
    let high_cpu = {
        let throttle = state.throttle_rx.borrow();
        throttle.active && throttle.reason.as_deref() == Some("high_cpu")
    };
    if high_cpu {
        tokio::select! {
            _ = state.shutdown_token.cancelled() => return false,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
    !state.shutdown_token.is_cancelled()
}

/// Processes up to `max_assets` pending Stage 2 AI indexing tasks (or staging tier upgrade tasks).
///
/// Returns the number of assets processed in this batch.
pub async fn process_stage2_batch(
    state: &Arc<AppState>,
    max_assets: usize,
) -> Result<usize, anyhow::Error> {
    if max_assets == 0 {
        return Ok(0);
    }

    let _worker_guard = state.ai.worker_lock.lock().await;

    let default_paths = state.default_paths.clone();
    let (ai_state, settings) = state
        .db
        .read(move |conn| {
            let st = repo::ai::get_ai_index_state(conn)?;
            let cfg = repo::settings::load_app_settings(conn, &default_paths)?;
            Ok((st, cfg))
        })
        .await?;

    if ai_state.paused || is_paused_by_power_or_throttle(state) {
        return Ok(0);
    }

    if !super::journal::drain(state).await? {
        return Ok(0);
    }
    let cache_dir = PathBuf::from(&settings.cache_dir);
    // Keep the OCR backend on the Text in Photos choice (also covers app start-up).
    state.ai.pipeline().ocr.set_quality(ai_state.ocr_quality);

    let mut active_tier = ai_state.active_vision_tier;
    let mut staging_vision_tier = ai_state.staging_vision_tier;
    if let Some(staging_tier) = staging_vision_tier {
        if promote_staging_tier_if_active_unused(state, active_tier, staging_tier).await? {
            active_tier = staging_tier;
            staging_vision_tier = None;
        }
    }

    if let Some(staging_tier) = staging_vision_tier {
        if !state.ai.pipeline().vision.is_tier_available(staging_tier) {
            return Ok(0);
        }
        return process_staging_tier_batch(
            state,
            staging_tier,
            settings.video_max_frames,
            &cache_dir,
            max_assets,
        )
        .await;
    }

    process_active_stage2_batch(
        state,
        active_tier,
        ai_state.ocr_quality,
        settings.video_max_frames,
        &cache_dir,
        max_assets,
    )
    .await
}

/// Returns `true` when switching from `active` to `target` should apply immediately instead of
/// running a background migration: the target model is installed and the active tier has nothing
/// worth keeping (its model is missing or it has no embeddings yet).
pub(crate) async fn can_switch_vision_tier_directly(
    state: &AppState,
    active: AiTier,
    target: AiTier,
) -> Result<bool, anyhow::Error> {
    let vision = &state.ai.pipeline().vision;
    if !vision.is_tier_available(target) {
        return Ok(false);
    }
    if !vision.is_tier_available(active) {
        return Ok(true);
    }
    let active_has_vectors = state
        .db
        .read(move |conn| repo::ai::tier_has_vision_embeddings(conn, active))
        .await?;
    Ok(!active_has_vectors)
}

/// Cuts over straight to `staging_tier` when the active tier is unused, so a fresh library does
/// not run a vision-only migration (no faces/OCR, 0% "analyzed") across the whole library first.
async fn promote_staging_tier_if_active_unused(
    state: &Arc<AppState>,
    active_tier: AiTier,
    staging_tier: AiTier,
) -> Result<bool, anyhow::Error> {
    if !can_switch_vision_tier_directly(state, active_tier, staging_tier).await? {
        return Ok(false);
    }
    let now_ms = Utc::now().timestamp_millis();
    let updated = state
        .db
        .write(move |conn| repo::ai::commit_vision_tier_cutover(conn, staging_tier, now_ms))
        .await?;
    tracing::info!(
        from = active_tier.as_str(),
        to = staging_tier.as_str(),
        "active vision tier unused; switched directly to staging tier"
    );
    let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
        active_vision_tier: updated.active_vision_tier,
        staging_vision_tier: updated.staging_vision_tier,
        paused: updated.paused,
    });
    Ok(true)
}

/// Read one batch after the last selected asset, with one eligible item of
/// lookahead. The caller holds worker_lock. When a cursor runs out, wrap
/// once so new, interrupted or previously deferred work is never forgotten.
async fn next_batch(
    state: &AppState,
    queue: repo::ai::AnalysisQueue,
    max_assets: usize,
) -> Result<(Vec<String>, bool), anyhow::Error> {
    let limit = max_assets
        .saturating_add(state.ai.decode_backoff_len())
        .saturating_add(1);
    let mut after = state
        .ai
        .cursor
        .lock()
        .take()
        .filter(|(q, _)| *q == queue)
        .map(|(_, p)| p);
    loop {
        let wrap = after.is_some();
        let page = state
            .db
            .read(move |conn| repo::ai::analysis_page(conn, queue, after.as_ref(), limit))
            .await?;
        let mut eligible = page
            .into_iter()
            .filter(|row| !state.ai.is_decode_backed_off(&row.id));
        let batch: Vec<_> = eligible.by_ref().take(max_assets).collect();
        let more = eligible.next().is_some();
        if batch.is_empty() && wrap {
            after = None;
            continue;
        }
        if more {
            if let Some(last) = batch.last() {
                *state.ai.cursor.lock() = Some((queue, last.clone()));
            }
        }
        return Ok((batch.into_iter().map(|p| p.id).collect(), more));
    }
}

async fn process_staging_tier_batch(
    state: &Arc<AppState>,
    staging_tier: AiTier,
    video_max_frames: u32,
    cache_dir: &Path,
    max_assets: usize,
) -> Result<usize, anyhow::Error> {
    let (asset_ids, more) = next_batch(
        state,
        repo::ai::AnalysisQueue::Staging(staging_tier),
        max_assets,
    )
    .await?;
    let mut processed = 0usize;
    // Job 0 reports per-batch progress. The dashboard reports queue totals.
    let total_staging = asset_ids.len() as u64;
    let mut engine_unavailable = false;
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);

    if !asset_ids.is_empty() {
        let ai = state.ai.clone();
        let staging_idx =
            tokio::task::spawn_blocking(move || ai.vision_index(staging_tier)).await??;
        let pipeline = Arc::clone(state.ai.pipeline());

        for asset_id in asset_ids {
            if state.shutdown_token.is_cancelled() || is_paused_by_power_or_throttle(state) {
                break;
            }
            if !backoff_if_high_cpu(state).await {
                break;
            }
            let paused_now = state
                .db
                .read(|conn| Ok(repo::ai::get_ai_index_state(conn)?.paused))
                .await
                .unwrap_or(false);
            if paused_now {
                break;
            }

            let aid_lookup = asset_id.clone();
            let (asset_opt, revision) = state
                .db
                .read(move |conn| {
                    let tx = conn.unchecked_transaction()?;
                    Ok((
                        repo::assets::get_asset_with_files(&tx, &RbacScope::AdminAll, &aid_lookup)?,
                        repo::ingest::media_revision(&tx, &aid_lookup)?,
                    ))
                })
                .await?;

            let Some((summary, files, folder, _)) = asset_opt else {
                continue;
            };
            let Some(src_file) = summary.kind.display_file(&files) else {
                continue;
            };
            let Some(src_path) = resolve_source_path_async(&folder, src_file).await else {
                state.ai.record_unreachable(&asset_id);
                continue;
            };

            let source = AnalysisSource::new(src_file, revision);
            let pipe = Arc::clone(&pipeline);
            let kind = summary.kind;
            let preview_path = cached_preview_path(cache_dir, &asset_id, revision);
            enum StagingInferOutcome {
                Ready(Vec<(i64, Vec<f32>)>, Vec<(String, f64)>),
                DecodeSkipped,
                EngineUnavailable,
            }
            let host = state.clone();
            let decode_path = src_path.clone();
            let inferred = tokio::task::spawn_blocking(move || {
                let _priority = truongphoto_core::process::background_priority();
                let cancelled=||analysis_interrupted(&host,epoch);
                let frames = match decode_frames_for_asset(
                    kind,
                    &src_path,
                    preview_path.as_deref(),
                    video_max_frames,
                    &cancelled,
                ) {
                    Ok(f) => f,
                    Err(err) => {
                        tracing::debug!(path = %src_path.display(), error = %err, "stage2 staging decode skipped");
                        return Ok::<_, AiError>(StagingInferOutcome::DecodeSkipped);
                    }
                };
                let _gate=host.resources.inference.read();
                if cancelled(){return Ok(StagingInferOutcome::DecodeSkipped);}
                let _indexing=host.resources.activity.indexing.start();
                let mut vecs = Vec::new();
                let mut seen_ts = std::collections::HashSet::new();
                for kf in frames {
                    if cancelled(){return Ok(StagingInferOutcome::DecodeSkipped);}
                    let Ok(kf)=kf else {return Ok(StagingInferOutcome::DecodeSkipped)};
                    if !seen_ts.insert(kf.timestamp_ms) {
                        continue;
                    }
                    match pipe.vision.embed_image(staging_tier, &kf.image) {
                        Ok(v) => vecs.push((kf.timestamp_ms, v)),
                        Err(e) if is_unavailable_engine_err(&e) => {
                            return Ok(StagingInferOutcome::EngineUnavailable);
                        }
                        Err(e) => return Err(e),
                    }
                }
                let mut raw_tags = Vec::new();
                for (_, vec) in &vecs {
                    if cancelled(){return Ok(StagingInferOutcome::DecodeSkipped);}
                    if let Ok(scored) = pipe.vision.score_tags_cancellable(staging_tier, vec, &cancelled) {
                        raw_tags.extend(scored);
                    }
                }
                let tags = merge_zero_shot_tags(raw_tags);
                Ok(StagingInferOutcome::Ready(vecs, tags))
            })
            .await??;

            if analysis_interrupted(state, epoch) {
                break;
            }
            let (vision_vecs, staging_tags) = match inferred {
                StagingInferOutcome::Ready(v, tags) => {
                    state.ai.clear_decode_failure(&asset_id);
                    (v, tags)
                }
                StagingInferOutcome::DecodeSkipped => {
                    note_decode_failure(state, &asset_id, &source, decode_path).await;
                    continue;
                }
                StagingInferOutcome::EngineUnavailable => {
                    // Vision model not installed or ORT unavailable; do not cut over prematurely.
                    engine_unavailable = true;
                    break;
                }
            };

            let min_next_vid = u32::try_from(staging_idx.flat_count()).unwrap_or(u32::MAX);
            let aid_write = asset_id.clone();
            let now_ms = Utc::now().timestamp_millis();
            state
                .db
                .write_batched_analysis(move |tx| {
                    if !source.still_current(tx, &aid_write)? {
                        return Ok(());
                    }
                    repo::ai::delete_vision_embeddings_for_asset(tx, staging_tier, &aid_write)?;
                    let mut next_vid = repo::ai::allocate_next_vision_vector_id(tx, staging_tier)?
                        .max(min_next_vid);
                    for (ts_ms, vec) in vision_vecs {
                        repo::ai::upsert_vision_embedding(
                            tx,
                            staging_tier,
                            next_vid,
                            &aid_write,
                            ts_ms,
                            now_ms,
                        )?;
                        super::journal::enqueue(tx, staging_tier.as_str(), next_vid, &vec)?;
                        next_vid = next_vid.saturating_add(1);
                    }
                    if !staging_tags.is_empty() {
                        repo::ai::insert_ai_tags_ignoring_rejected(
                            tx,
                            &aid_write,
                            &staging_tags,
                            staging_tier.vision_model_id(),
                            now_ms,
                        )?;
                    }
                    Ok(())
                })
                .await?;

            processed += 1;
            let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                job_id: 0,
                kind: format!("stage2_tier_upgrade:{}", staging_tier.as_str()),
                status: JobStatus::Running,
                processed: processed as u64,
                total: Some(total_staging),
                message: None,
            });
        }
    }

    if !super::journal::drain(state).await?
        || more
        || engine_unavailable
        || analysis_interrupted(state, epoch)
    {
        return Ok(processed);
    }
    // Recheck the live queue before cutting over, including work newer
    // than the cursor. The old scan counted every asset twice per batch.
    let remaining = state
        .db
        .read(move |conn| repo::ai::list_assets_needing_staging_tier(conn, staging_tier, 1))
        .await?;
    let staging_model_ready = state.ai.pipeline().vision.is_tier_available(staging_tier);

    if !analysis_interrupted(state, epoch)
        && staging_model_ready
        && remaining.is_empty()
        && !state.ai.compaction_deferred()
    {
        // Don't switch if the staged data is missing or the derived graph
        // could not be built. A database-only restore can leave mappings to
        // slots that do not exist in the restored store.
        let checked = state
            .db
            .read(move |db| {
                let mut stmt = db.prepare(
                "SELECT vector_id FROM vision_embeddings WHERE model_tier=?1 ORDER BY vector_id"
            )?;
                let slots = stmt
                    .query_map([staging_tier.as_str()], |row| row.get::<_, u32>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(slots)
            })
            .await?;
        let monitor = state.clone();
        let invalid = tokio::task::spawn_blocking(move || -> Result<_, AiError> {
            let _priority = truongphoto_core::process::background_priority();
            let idx = monitor.ai.vision_index(staging_tier)?;
            match idx.prepare_updates(|| analysis_interrupted(&monitor, epoch)) {
                Err(AiError::Cancelled) => return Ok(None),
                result => result?,
            }
            let mut invalid = Vec::new();
            for (i, id) in checked.into_iter().enumerate() {
                if i % 256 == 0 && analysis_interrupted(&monitor, epoch) {
                    return Ok(None);
                }
                if !idx.has_embedding(id) {
                    invalid.push(id);
                }
            }
            if invalid.is_empty() && (idx.delta_len() > 0 || idx.needs_compaction()) {
                match idx.rebuild_until(|| analysis_interrupted(&monitor, epoch)) {
                    Err(AiError::Cancelled) => {
                        monitor.ai.defer_compaction(Duration::from_secs(60));
                        return Ok(None);
                    }
                    Err(err) => {
                        monitor.ai.defer_compaction(Duration::from_secs(300));
                        return Err(err);
                    }
                    Ok(()) => {}
                }
            }
            Ok(Some(invalid))
        })
        .await??;
        let Some(invalid) = invalid else {
            return Ok(processed);
        };
        if analysis_interrupted(state, epoch) {
            return Ok(processed);
        }
        if !invalid.is_empty() {
            // Only requeue missing staged vectors. The active search stays available.
            state
                .db
                .write(move |db| {
                    let tx = db.transaction()?;
                    {
                        let mut remove = tx.prepare_cached(
                            "DELETE FROM vision_embeddings WHERE model_tier=?1 AND vector_id=?2",
                        )?;
                        for slot in invalid {
                            remove.execute(truongphoto_db::rusqlite::params![
                                staging_tier.as_str(),
                                slot
                            ])?;
                        }
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
            state.ai.notify_work();
            return Ok(processed);
        }
        let now_ms = Utc::now().timestamp_millis();
        let result = state
            .db
            .write(move |db| repo::ai::finish_staging(db, staging_tier, now_ms))
            .await?;
        let Some((updated, retired)) = result else {
            return Ok(processed);
        };
        if let Some(old) = retired {
            let ai = state.ai.clone();
            tokio::task::spawn_blocking(move || ai.retire_vision_index(old)).await?;
        }

        let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
            active_vision_tier: updated.active_vision_tier,
            staging_vision_tier: updated.staging_vision_tier,
            paused: updated.paused,
        });
        let _ = state.ws_tx.send(WsServerEvent::JobProgress {
            job_id: 0,
            kind: format!("stage2_tier_upgrade:{}", staging_tier.as_str()),
            status: JobStatus::Completed,
            processed: processed as u64,
            total: Some(total_staging),
            message: Some(format!("Cut over to {}", staging_tier.as_str())),
        });
    }

    Ok(processed)
}

/// Photos sent back for a Smart Search embedding at a time (see `VisionRequeue`).
const VISION_REQUEUE_CHUNK: usize = 256;

/// Sends a chunk of photos analysed without an `active_tier` vision embedding back for one when
/// due (see `VisionRequeue`). Keeps the Stage 2 queue a plain `ai_stage` lookup instead of
/// checking every photo for an embedding.
async fn requeue_missing_vision_if_due(
    state: &Arc<AppState>,
    active_tier: AiTier,
) -> Result<(), anyhow::Error> {
    if !state.ai.vision_requeue.lock().due_for(active_tier) {
        return Ok(());
    }
    let requeued = state
        .db
        .write(move |conn| {
            repo::ai::requeue_assets_missing_vision(conn, active_tier, VISION_REQUEUE_CHUNK)
        })
        .await?;
    if requeued > 0 {
        tracing::info!(
            requeued,
            tier = active_tier.as_str(),
            "photos queued again for a Smart Search embedding"
        );
    }
    *state.ai.vision_requeue.lock() = if requeued > 0 {
        VisionRequeue::Sent {
            tier: active_tier,
            vision_worked: false,
        }
    } else {
        VisionRequeue::Stopped(active_tier)
    };
    Ok(())
}

async fn process_active_stage2_batch(
    state: &Arc<AppState>,
    active_tier: AiTier,
    ocr_quality: OcrQuality,
    video_max_frames: u32,
    cache_dir: &Path,
    max_assets: usize,
) -> Result<usize, anyhow::Error> {
    let pipe = state.ai.pipeline();
    let available = Engines {
        vision: pipe.vision.is_tier_available(active_tier),
        faces: pipe.faces.available(),
        ocr: pipe.ocr.available(),
    };
    if !available.any() {
        return Ok(0);
    }
    // New and explicitly refreshed photos come first. Scan for older missing
    // embeddings only between chunks, never once per photo or completed batch.
    let queue = repo::ai::AnalysisQueue::Active;
    let (mut asset_ids, _) = next_batch(state, queue, max_assets).await?;
    if available.vision
        && asset_ids.is_empty()
        && state.ai.vision_requeue.lock().due_for(active_tier)
    {
        requeue_missing_vision_if_due(state, active_tier).await?;
        (asset_ids, _) = next_batch(state, queue, max_assets).await?;
    }

    // A database + vector restore may already have every model result.
    // Check the missing graph even if the analysis queue is empty, without
    // creating an empty store or warming any inference sessions.
    let need_index = available.vision
        && (!asset_ids.is_empty()
            || (!state.ai.compaction_deferred() && state.ai.vision_needs_maintenance(active_tier)));
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let vision_idx = if need_index {
        let monitor = state.clone();
        let next = tokio::task::spawn_blocking(move || -> Result<_, AiError> {
            let _priority = truongphoto_core::process::background_priority();
            let idx = monitor.ai.vision_index(active_tier)?;
            idx.prepare_updates(|| analysis_interrupted(&monitor, epoch))?;
            Ok(idx)
        })
        .await?;
        match next {
            Err(AiError::Cancelled) => return Ok(0),
            result => Some(result?),
        }
    } else {
        None
    };
    let faces_idx = Arc::clone(state.ai.faces_index());
    let pipeline = Arc::clone(state.ai.pipeline());
    // The dashboard supplies library totals on demand. This event covers
    // only this batch and avoids two library-wide counts every 16 photos.
    let total_pending = asset_ids.len() as u64;
    let mut processed = 0usize;

    for asset_id in asset_ids {
        if state.shutdown_token.is_cancelled() || is_paused_by_power_or_throttle(state) {
            break;
        }
        if !backoff_if_high_cpu(state).await {
            break;
        }
        let paused_now = state
            .db
            .read(|conn| Ok(repo::ai::get_ai_index_state(conn)?.paused))
            .await
            .unwrap_or(false);
        if paused_now {
            break;
        }

        let aid_lookup = asset_id.clone();
        let (asset_opt, needed, revision) = state
            .db
            .read(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let needed =
                    repo::analysis::needed(&tx, &aid_lookup, active_tier, ocr_quality, available)?;
                let asset = if needed.any() {
                    repo::assets::get_asset_with_files(&tx, &RbacScope::AdminAll, &aid_lookup)?
                } else {
                    None
                };
                Ok((
                    asset,
                    needed,
                    repo::ingest::media_revision(&tx, &aid_lookup)?,
                ))
            })
            .await?;
        if !needed.any() {
            state
                .db
                .write_batched_analysis(move |tx| {
                    // A newly edited file must keep its pending stage. A
                    // concurrent refresh can also make an engine necessary.
                    if repo::ingest::media_revision(tx, &asset_id)? == revision
                        && !repo::analysis::needed(
                            tx,
                            &asset_id,
                            active_tier,
                            ocr_quality,
                            available,
                        )?
                        .any()
                    {
                        repo::ai::mark_asset_ai_stage(
                            tx,
                            &asset_id,
                            2,
                            Utc::now().timestamp_millis(),
                        )?;
                    }
                    Ok(())
                })
                .await?;
            processed += 1;
            continue;
        }
        let Some((summary, files, folder, _)) = asset_opt else {
            continue;
        };
        let Some(src_file) = summary.kind.display_file(&files) else {
            continue;
        };
        let Some(src_path) = resolve_source_path_async(&folder, src_file).await else {
            state.ai.record_unreachable(&asset_id);
            continue;
        };

        let source = AnalysisSource::new(src_file, revision);
        let pipe = Arc::clone(&pipeline);
        let kind = summary.kind;
        let preview_path = cached_preview_path(cache_dir, &asset_id, revision);
        let host = state.clone();
        let decode_path = src_path.clone();
        let inferred = tokio::task::spawn_blocking(move || {
            let _priority = truongphoto_core::process::background_priority();
            let cancelled=||analysis_interrupted(&host,epoch);
            if cancelled(){return Ok::<_, AiError>(None);}
            let frames = match decode_frames_for_asset(
                kind,
                &src_path,
                preview_path.as_deref(),
                if needed.vision {video_max_frames} else {1},
                &cancelled,
            ) {
                Ok(f) => f,
                Err(err) => {
                    tracing::debug!(path = %src_path.display(), error = %err, "stage2 decode skipped");
                    return Ok::<_, AiError>(None);
                }
            };
            let mut frames=frames;
            let Some(Ok(primary))=frames.next() else {return Ok(None)};

            let _gate=host.resources.inference.read();
            if cancelled(){return Ok(None);}
            // Only Maximum overlaps vision with the face and OCR engines.
            // Balanced avoids simultaneous transient allocations and CPU pools.
            let parallel=host.resources.policy.read().mode==super::resources::Mode::Maximum;
            // Skip redundant SigLIP2 vision inference when embeddings for `active_tier` already exist
            // (e.g. after installing Face or OCR models on an already vision-indexed library).
            let (vision_res, ((faces, faces_engine_ok), (ocr, ocr_engine_ok, ocr_completed))) =
                std::thread::scope(|s| {
                    let run_vision = || {
                        if !needed.vision {
                            return (Vec::new(), Vec::new(), false);
                        }
                        let _indexing=host.resources.activity.indexing.start();
                        let mut vision_vecs = Vec::new();
                        let mut raw_tags = Vec::new();
                        let mut vision_ok = true;

                        let first = std::iter::once(Ok(std::borrow::Cow::Borrowed(&primary)));
                        for kf in first.chain(frames.map(|frame|frame.map(std::borrow::Cow::Owned))) {
                            if cancelled(){vision_ok=false;break;}
                            let Ok(kf)=kf else {vision_ok=false;break};
                            match pipe.vision.embed_image(active_tier, &kf.image) {
                                Ok(vec) => {
                                    if cancelled(){vision_ok=false;break;}
                                    if let Ok(scored) =
                                        pipe.vision.score_tags_cancellable(active_tier, &vec, &cancelled)
                                    {
                                        raw_tags.extend(scored);
                                    }
                                    vision_vecs.push((kf.timestamp_ms, vec));
                                }
                                Err(e) => {
                                    tracing::debug!(error=%e, "image search skipped for asset");
                                    vision_ok = false;
                                    break;
                                }
                            }
                        }
                        (vision_vecs, raw_tags, vision_ok)
                    };

                    let run_primary=||{
                    let primary_img = &primary.image;
                    let (faces, faces_engine_ok) = if !needed.faces || cancelled() {
                        (Vec::new(), false)
                    } else {
                        let _detect=host.resources.activity.recognition.start();
                        match pipe.faces.detect_and_embed_cancellable(primary_img,&cancelled) {
                            Ok(detected) => (detected, true),
                            Err(e) if is_unavailable_engine_err(&e) => (Vec::new(), false),
                            Err(e) => {
                                tracing::debug!(error = %e, "face detection skipped for asset");
                                (Vec::new(), false)
                            }
                        }
                    };

                    let (ocr, ocr_engine_ok, ocr_completed) = if !needed.ocr || cancelled() {
                        (None, false, false)
                    } else {
                        let _text=host.resources.activity.text.start();
                        match pipe.ocr.recognize_cancellable(primary_img,&cancelled) {
                            Ok(res) if res.full_text.trim().chars().count() >= 2 => {
                                (Some(res), true, true)
                            }
                            Ok(_) => (None, true, true),
                            Err(e) if is_unavailable_engine_err(&e) => (None, false, false),
                            Err(e) => {
                                tracing::debug!(error = %e, "OCR skipped for asset");
                                (None, false, false)
                            }
                        }
                    };

                    ((faces, faces_engine_ok), (ocr, ocr_engine_ok, ocr_completed))
                    };
                    if parallel && needed.vision && (needed.faces || needed.ocr) {
                        let vision_handle=s.spawn(run_vision);
                        let primary_result=run_primary();
                        let vision_out=vision_handle.join().map_err(|_|AiError::Ort("vision inference worker thread panicked".into()))?;
                        Ok::<_,AiError>((vision_out,primary_result))
                    }else{
                        Ok((run_vision(),run_primary()))
                    }
                })?;

            let (vision_vecs, raw_tags, vision_ok) = vision_res;
            let (img_w, img_h) = primary.image.dimensions();
            let face_qualities = faces.iter().map(|f| f.quality(img_w, img_h)).collect();

            Ok(Some(InferredAssetData {
                vision_vecs,
                vision_ok,
                faces_engine_ok,
                ocr_engine_ok,
                ocr_completed,
                tags: merge_zero_shot_tags(raw_tags),
                faces,
                face_qualities,
                ocr,
            }))
        })
        .await??;

        if analysis_interrupted(state, epoch) {
            break;
        }
        let Some(data) = inferred else {
            note_decode_failure(state, &asset_id, &source, decode_path).await;
            continue;
        };
        let completed = Engines {
            vision: data.vision_ok,
            faces: data.faces_engine_ok,
            ocr: data.ocr_engine_ok,
        };
        if needed.vision {
            state.ai.vision_requeue.lock().note_vision(data.vision_ok);
        }
        let mark_stage2 = completed.mask() == needed.mask();
        if mark_stage2 {
            state.ai.clear_decode_failure(&asset_id);
        } else {
            state.ai.record_unreachable(&asset_id);
        }
        let min_vision_vid = u32::try_from(vision_idx.as_ref().map_or(0, |idx| idx.flat_count()))
            .unwrap_or(u32::MAX);
        let min_face_vid = u32::try_from(faces_idx.flat_count()).unwrap_or(u32::MAX);
        let has_faces = !data.faces.is_empty();
        let aid_write = asset_id.clone();
        let now_ms = Utc::now().timestamp_millis();

        let stored_faces = faces_idx.clone();
        state
            .db
            .write_batched_ai(move |tx| {
                if !source.still_current(tx,&aid_write)? {
                    return Ok(());
                }
                repo::analysis::record(tx,&aid_write,ocr_quality,needed,completed)?;
                if data.vision_ok {
                    repo::ai::delete_vision_embeddings_for_asset(tx, active_tier, &aid_write)?;
                    let mut next_vid = repo::ai::allocate_next_vision_vector_id(tx, active_tier)?
                        .max(min_vision_vid);
                    let mut seen_ts =
                        std::collections::HashSet::with_capacity(data.vision_vecs.len());
                    for (ts_ms, vec) in data.vision_vecs {
                        if !seen_ts.insert(ts_ms) {
                            continue;
                        }
                        repo::ai::upsert_vision_embedding(
                            tx,
                            active_tier,
                            next_vid,
                            &aid_write,
                            ts_ms,
                            now_ms,
                        )?;
                        super::journal::enqueue(tx,active_tier.as_str(),next_vid,&vec)?;
                        next_vid = next_vid.saturating_add(1);
                    }
                    tx.execute("DELETE FROM media_tags WHERE asset_id=?1 AND source='ai' AND state='active'",[&aid_write])?;
                    repo::ai::insert_ai_tags_ignoring_rejected(
                        tx,
                        &aid_write,
                        &data.tags,
                        active_tier.vision_model_id(),
                        now_ms,
                    )?;
                }

                if data.faces_engine_ok {
                    // Replace only detections the user has not grouped or reviewed.
                    // Overlap suppression keeps existing assignments and ignored faces intact.
                    tx.execute("DELETE FROM faces WHERE asset_id=?1 AND person_id IS NULL AND assigned_by!='manual' AND ignored=0",[&aid_write])?;
                }
                if !data.faces.is_empty() {
                    let mut next_fvid =
                        repo::ai::allocate_next_face_vector_id(tx)?.max(min_face_vid);
                    let mut claimed=std::collections::HashSet::new();
                    let mut boxes=Vec::new();
                    let mut stmt=tx.prepare_cached("SELECT f.id,f.person_id,f.bbox_x,f.bbox_y,f.bbox_w,f.bbox_h,
                           f.vector_id,e.vector_id
                        FROM faces f LEFT JOIN face_embeddings e ON e.face_id=f.id WHERE f.asset_id=?1")?;
                    let mut rows=stmt.query([&aid_write])?;
                    while let Some(row)=rows.next()? {
                        let pid=row.get::<_,Option<String>>(1)?;
                        if let Some(id)=pid.as_ref(){claimed.insert(id.clone());}
                        let slot=row.get::<_,Option<u32>>(6)?;
                        let missing=slot!=row.get::<_,Option<u32>>(7)? ||
                            !slot.is_some_and(|n|stored_faces.has_embedding(n));
                        let repair=if missing{Some((row.get::<_,String>(0)?,pid))}else{None};
                        boxes.push(([row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?],repair));
                    }
                    drop(rows);
                    drop(stmt);
                    let mut prior=tx.prepare_cached("SELECT person_id,slot,x,y,w,h,ignored FROM previous_face_choices WHERE asset_id=?1")?
                        .query_map([&aid_write],|r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,u32>(1)?,
                            [r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?],r.get::<_,bool>(6)?)))?
                        .collect::<Result<Vec<_>,_>>()?;
                    let mut detections:Vec<_>=data.faces.into_iter().zip(data.face_qualities).collect();
                    detections.sort_by(|a,b|b.1.total_cmp(&a.1));
                    for (face,quality) in detections {
                        let bbox=[face.bbox_x,face.bbox_y,face.bbox_w,face.bbox_h];
                        if let Some((_,repair))=boxes.iter_mut().find(|(old,_)|same_detection(*old,bbox)){
                            // A database-only restore keeps box geometry and human decisions.
                            // Attach fresh bytes once, without creating another face or identity.
                            if let Some((id,pid))=repair.take(){
                                let slot=next_fvid;
                                next_fvid=next_fvid.saturating_add(1);
                                tx.execute("DELETE FROM face_embeddings WHERE face_id=?1",[&id])?;
                                tx.execute("UPDATE faces SET vector_id=?2 WHERE id=?1",truongphoto_db::rusqlite::params![id,slot])?;
                                tx.execute("INSERT INTO face_embeddings(vector_id,face_id,created_at_ms) VALUES(?1,?2,?3)",
                                    truongphoto_db::rusqlite::params![slot,id,now_ms])?;
                                repo::ai::set_face_quality(tx,&id,quality)?;
                                super::journal::enqueue(tx,"faces",slot,&face.embedding)?;
                                if let Some(pid)=pid{
                                    tx.execute("INSERT OR IGNORE INTO pending_centroids VALUES(?1)",[pid])?;
                                }
                            }
                            continue;
                        }
                        boxes.push((bbox,None));
                        let restore=prior.iter().position(|(_,slot,old,_)|same_detection(*old,bbox) &&
                            stored_faces.flat().get_f32(*slot).is_some_and(|v|v.iter().zip(&face.embedding).map(|(a,b)|a*b).sum::<f32>()>=0.70));
                        let mut ignored=false;
                        let (person_id, assigned_by) = if let Some(i)=restore {
                            let (pid,_,_,hide)=prior.swap_remove(i);
                            ignored=hide;
                            if pid.as_ref().is_some_and(|id|claimed.contains(id)){continue;}
                            if let Some(id)=&pid {
                                tx.execute("INSERT OR IGNORE INTO pending_centroids VALUES(?1)",[id])?;
                                claimed.insert(id.clone());
                            }
                            (pid,"manual")
                        } else {
                            // Do matching after the vector is durable and outside
                            // the SQLite writer. All paths use the same evidence.
                            (None, "unassigned")
                        };

                        let fvid = next_fvid;
                        next_fvid = next_fvid.saturating_add(1);
                        let face_id = Uuid::new_v4().to_string();
                        repo::ai::insert_face_with_embedding(
                            tx,
                            &face_id,
                            &aid_write,
                            person_id.as_deref(),
                            (face.bbox_x, face.bbox_y, face.bbox_w, face.bbox_h),
                            face.det_score,
                            fvid,
                            assigned_by,
                            now_ms,
                        )?;
                        if assigned_by=="unassigned" {tx.execute("INSERT INTO pending_face_groups VALUES(?1)",[&face_id])?;}
                        if ignored {tx.execute("UPDATE faces SET ignored=1 WHERE id=?1",[&face_id])?;}
                        repo::ai::set_face_quality(tx, &face_id, quality)?;
                        super::journal::enqueue(tx,"faces",fvid,&face.embedding)?;
                    }
                }

                if data.faces_engine_ok {tx.execute("DELETE FROM previous_face_choices WHERE asset_id=?1",[&aid_write])?;}
                let mut ocr_saved = false;
                if let Some(ocr) = data.ocr {
                    let trimmed = ocr.full_text.trim();
                    if trimmed.chars().count() >= 2 {
                        repo::ai::upsert_ocr_document(
                            tx,
                            &aid_write,
                            trimmed,
                            ocr.lang_hint.as_deref(),
                            &ocr.model_id,
                            now_ms,
                        )?;
                        ocr_saved = true;
                    }
                }
                if data.ocr_completed && !ocr_saved {
                    // The current model found no text: drop any text the other model read.
                    repo::ai::delete_ocr_document(tx, &aid_write)?;
                }

                if mark_stage2 {
                    repo::ai::mark_asset_ai_stage(tx, &aid_write, 2, now_ms)?;
                }

                Ok(())
            })
            .await?;
        if has_faces {
            state
                .ai
                .pending_faces
                .store(true, std::sync::atomic::Ordering::Release);
        }

        if mark_stage2 {
            processed += 1;
            let status = if (processed as u64) >= total_pending {
                JobStatus::Completed
            } else {
                JobStatus::Running
            };
            let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                job_id: 0,
                kind: "stage2_ai".to_string(),
                status,
                processed: processed as u64,
                total: Some(total_pending),
                message: None,
            });
        }
    }

    if !super::journal::drain(state).await? || is_paused_by_power_or_throttle(state) {
        return Ok(processed);
    }
    if !state.ai.compaction_deferred() {
        for idx in vision_idx.into_iter().chain(std::iter::once(faces_idx)) {
            if !idx.needs_compaction() {
                continue;
            }
            if is_paused_by_power_or_throttle(state) || state.shutdown_token.is_cancelled() {
                break;
            }
            let monitor = state.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                let _priority = truongphoto_core::process::background_priority();
                idx.rebuild_until(|| analysis_interrupted(&monitor, epoch))
            })
            .await?
            {
                if matches!(err, AiError::Cancelled) {
                    state.ai.defer_compaction(Duration::from_secs(60));
                    break;
                }
                tracing::warn!(error=%err,"Deferring vector index compaction after failure");
                state.ai.defer_compaction(Duration::from_secs(300));
                break;
            }
        }
    }

    Ok(processed)
}

/// Runs deterministic face matching against existing person centroids first, then Chinese Whispers
/// clustering over any remaining unassigned faces in `faces_index`.
pub async fn run_face_clustering(state: &Arc<AppState>) -> Result<ClusterFacesResponse, AppError> {
    group_faces(state, false).await
}

fn grouping_interrupted(state: &AppState, epoch: u64, incremental: bool) -> bool {
    if incremental {
        return analysis_interrupted(state, epoch);
    }
    // Explicit grouping can run when indexing is paused. A new chat,
    // Gaming or an explicit resource release still takes priority.
    state.shutdown_token.is_cancelled()
        || state.resources.constrained()
        || state.resources.busy()
        || state
            .resources
            .analysis_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != epoch
}

// Grouping runs every 256 new assets and at the end of an import.
// For one batch a direct scan, or a saved graph with a flat overlay, is
// much cheaper than rebuilding a graph over all earlier detections.
const GROUP_BATCH: usize = 256;

fn pending_face_neighborhood(
    index: &truongphoto_ai::HybridVectorIndex,
    pending: &roaring::RoaringBitmap,
    allowed: &roaring::RoaringBitmap,
    threshold: f32,
    stop: impl Fn() -> bool + Sync,
) -> Result<Option<Vec<u32>>, AiError> {
    if stop() {
        return Err(AiError::Cancelled);
    }
    let pending = pending & allowed;
    let small = pending.len() <= GROUP_BATCH as u64
        || allowed.len() <= truongphoto_ai::vector::DELTA_COMPACT_THRESHOLD as u64;
    if !small && !index.prepare_grouping(allowed, &stop)? {
        return Ok(None);
    }
    let mut affected = pending.clone();
    for slot in pending {
        if stop() {
            return Err(AiError::Cancelled);
        }
        let Some(v) = index.flat().get_f32(slot) else {
            return Ok(None);
        };
        let hits = if small {
            index.search_hybrid_until(&v, allowed, 96, &stop)?.0
        } else {
            index.search_hnsw(&v, allowed, 96)?
        };
        affected.extend(
            hits.into_iter()
                .filter_map(|(id, sim)| (sim >= threshold).then_some(id)),
        );
    }
    if stop() {
        return Err(AiError::Cancelled);
    }
    Ok(Some(affected.into_iter().collect()))
}

#[test]
fn small_face_batch_finds_prior_neighbors_without_building_a_graph() {
    use roaring::RoaringBitmap;
    let tmp = tempfile::tempdir().unwrap();
    let index = truongphoto_ai::HybridVectorIndex::open_deferred(tmp.path(), "faces", 4).unwrap();
    let q = [1., 0., 0., 0.];
    for i in [0, 2, 3, 4] {
        index.add(i, &q).unwrap();
    }
    index.add(1, &[0., 1., 0., 0.]).unwrap();
    index.add(5, &[0.8, 0.6, 0., 0.]).unwrap();
    index.mark_deleted(3).unwrap();
    let pending = RoaringBitmap::from_iter([0, 4]);
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..1500);
    allowed.remove(4);
    let nearby = pending_face_neighborhood(&index, &pending, &allowed, 0.54, || false).unwrap();
    assert_eq!(nearby.unwrap(), [0, 2, 5]);
    assert!(!index.graph_loaded());
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let interrupted = pending_face_neighborhood(&index, &pending, &allowed, 0.54, || {
        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2
    });
    assert!(matches!(interrupted, Err(AiError::Cancelled)));
    assert!(!index.graph_loaded());
}

// The representative lookup already scores each candidate. Reuse that
// pass for small imports, keeping at most 4096 * 64 indices (2 MiB on a
// 64-bit desktop). None means to run the original comparison in full.
const MAX_CACHED_FACES: usize = 4096;
const MAX_CACHED_PROFILES: usize = 64;

fn profiles_for_face(
    query: &[f32],
    centroids: &[(String, Vec<f32>)],
    candidates: Option<Vec<usize>>,
    relevant: &mut std::collections::HashSet<String>,
    cache: bool,
) -> Option<Vec<usize>> {
    use truongphoto_ai::vector::flat_store::dot_f32;
    // Centroids were normalized above. Old stores can have non-unit
    // vectors, in which case the inner product isn't a cosine bound.
    let unit = cache && query.len() == 512 && (0.99..=1.01).contains(&dot_f32(query, query));
    let mut shortlist = unit.then(Vec::new);
    let mut inspect = |i: usize| {
        let (id, center) = &centroids[i];
        let score = dot_f32(center, query);
        if (0.395..0.625).contains(&score) {
            relevant.insert(id.clone());
        }
        // A representative cannot vote below 0.40. The weakest
        // independently supported match is 0.42 and the largest margin
        // is 0.06, so even a runner-up must reach 0.36 to affect it.
        // Keep a wide allowance for half precision and recompute the
        // exact cosine for every retained candidate, in the same order.
        if score >= 0.30 {
            if let Some(ids) = shortlist.as_mut() {
                if ids.len() < MAX_CACHED_PROFILES {
                    ids.push(i);
                } else {
                    shortlist = None;
                }
            }
        }
    };
    if let Some(ids) = candidates {
        ids.into_iter().for_each(&mut inspect);
    } else {
        (0..centroids.len()).for_each(&mut inspect);
    }
    shortlist
}

#[test]
fn reusing_face_candidates_keeps_runner_ups_and_manual_review_decisions() {
    use std::collections::HashSet;
    let make = |similarity: f32| {
        let mut row = vec![0.0; 512];
        row[0] = similarity;
        row[1] = (1.0 - similarity * similarity).sqrt();
        row
    };
    let query = make(1.0);
    let reps: Arc<[Vec<f32>]> = Arc::from([make(0.54), make(0.52)]);
    for score in [
        0.18, 0.299, 0.3999, 0.40, 0.42, 0.44, 0.46, 0.49, 0.50, 0.52, 0.55, 0.62, 0.635, 0.75,
    ] {
        for runner in [
            -0.3, 0.2999, 0.30, 0.3599, 0.36, 0.38, 0.399, 0.45, 0.51, 0.59, 0.70,
        ] {
            let known = vec![
                ("candidate".to_owned(), make(score)),
                ("other".to_owned(), make(runner)),
                ("distant".to_owned(), make(0.1)),
            ];
            let order = vec![2, 1, 0];
            let kept = profiles_for_face(
                &query,
                &known,
                Some(order.clone()),
                &mut HashSet::new(),
                true,
            )
            .unwrap();
            assert!(!kept.contains(&2));
            for (minimum, margin) in [(0.50, 0.04), (0.52, 0.04), (0.55, 0.06)] {
                for quality in [0.11, 0.99] {
                    let classify = |ids: &[usize]| {
                        let decision = match_with_limits(
                            &query,
                            ids.iter()
                                .map(|&i| (known[i].0.as_str(), known[i].1.as_slice())),
                            |id| (id == "candidate").then(|| reps.clone()),
                            quality,
                            minimum,
                            margin,
                        );
                        match decision {
                            FaceMatch::Existing(id) => id,
                            FaceMatch::Ambiguous => "review".to_owned(),
                            FaceMatch::Unknown => "unknown".to_owned(),
                        }
                    };
                    assert_eq!(
                        classify(&order),
                        classify(&kept),
                        "scores {score} and {runner}"
                    );
                }
            }
        }
    }
    let many = (0..=MAX_CACHED_PROFILES)
        .map(|i| (i.to_string(), make(0.54)))
        .collect::<Vec<_>>();
    let mut read = HashSet::new();
    assert!(profiles_for_face(&query, &many, None, &mut read, true).is_none());
    assert_eq!(read.len(), many.len());
    let mut scaled = query;
    scaled[0] = 0.3;
    assert!(profiles_for_face(&scaled, &many[..1], None, &mut read, true).is_none());
    assert!(profiles_for_face(&make(1.0), &many[..1], None, &mut read, false).is_none());
}

async fn group_faces(
    state: &Arc<AppState>,
    incremental: bool,
) -> Result<ClusterFacesResponse, AppError> {
    let epoch = state
        .resources
        .analysis_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    let host = state.clone();
    if grouping_interrupted(state, epoch, incremental) {
        return Err(AppError::conflict(
            "Face grouping paused. Exit Gaming mode, free memory or wait for the current chat to finish.",
        ));
    }
    let faces_idx = Arc::clone(state.ai.faces_index());
    let limits = state.resources.policy.read().clone();
    let minimum = limits.min_appearances as usize;
    use super::resources::Sensitivity;
    let (min_score, margin, cluster_score) = match limits.sensitivity {
        Sensitivity::Conservative => (0.55, 0.06, 0.58),
        Sensitivity::Balanced => (0.52, 0.04, DEFAULT_CW_SIM_THRESHOLD),
        Sensitivity::Aggressive => (0.50, 0.04, 0.53),
    };
    let slots = if incremental {
        let (pending,allowed)=state.db.read(move|db|{
            let pending=db.prepare("SELECT f.vector_id FROM pending_face_groups p JOIN faces f ON f.id=p.face_id
                WHERE f.person_id IS NULL AND f.ignored=0 AND f.assigned_by!='manual' AND f.vector_id IS NOT NULL")?
                .query_map([],|r|r.get::<_,u32>(0))?.collect::<Result<roaring::RoaringBitmap,_>>()?;
            let allowed=if !pending.is_empty() && pending.len()<1024 {
                db.prepare("SELECT f.vector_id FROM faces f JOIN assets a ON a.id=f.asset_id
                    WHERE f.person_id IS NULL AND f.assigned_by!='manual' AND f.ignored=0
                      AND a.is_hidden=0 AND a.deleted_at_ms IS NULL AND f.vector_id IS NOT NULL")?
                    .query_map([],|r|r.get::<_,u32>(0))?.collect::<Result<roaring::RoaringBitmap,_>>()?
            }else{Default::default()};
            Ok((pending,allowed))
        }).await?;
        if pending.is_empty() {
            return Ok(ClusterFacesResponse::default());
        }
        if allowed.len() > 1024 {
            state.ai.note_face_grouping();
            let idx = faces_idx.clone();
            let monitor = state.clone();
            tokio::task::spawn_blocking(move || {
                let stop = || analysis_interrupted(&monitor, epoch);
                match pending_face_neighborhood(
                    &idx,
                    &pending,
                    &allowed,
                    cluster_score - 0.04,
                    stop,
                ) {
                    Ok(rows) => Ok(rows),
                    Err(AiError::Cancelled) => Err(AppError::conflict("Face grouping paused.")),
                    // A missing or damaged accelerator should still allow
                    // the full grouping pass to consider all unassigned rows.
                    Err(_) => Ok(None),
                }
            })
            .await
            .map_err(|e| AppError::internal(e.to_string()))??
        } else {
            None
        }
    } else {
        None
    };
    let (unassigned, existing_centroids_raw, review_revision) = state
        .db
        .read(move |db| {
            let revision = repo::people_history::revision(db)?;
            let rows = repo::ai::unassigned_for_slots(db, slots.as_deref())?;
            let centroids = if rows.is_empty() {
                Vec::new()
            } else {
                repo::ai::list_person_centroids(db)?
            };
            Ok((rows, centroids, revision))
        })
        .await?;
    if unassigned.is_empty() {
        return Ok(ClusterFacesResponse::default());
    }

    // The full gallery can have millions of detections. The representative
    // query must only sort faces for people whose samples we might consult.
    let monitor = state.clone();
    let idx = faces_idx.clone();
    let (known, unassigned, existing_centroids, relevant, mut cached_profiles) =
        tokio::task::spawn_blocking(move || {
            // Keep profile decoding off the async executor. Use the same
            // normalized vectors to pick samples and to make the final match.
            let stop = || grouping_interrupted(&monitor, epoch, incremental);
            let mut existing_centroids = Vec::with_capacity(existing_centroids_raw.len());
            for (i, (id, _, blob)) in existing_centroids_raw.into_iter().enumerate() {
                if i % 128 == 0 && stop() {
                    return Err(AppError::conflict("Face grouping paused."));
                }
                if let Some(mut row) = decode_centroid_le(&blob) {
                    truongphoto_ai::vector::flat_store::normalize_in_place(&mut row);
                    existing_centroids.push((id, row));
                }
            }
            let known = truongphoto_ai::clustering::FaceNeighbors::for_queries_until(
                existing_centroids.iter().map(|(_, v)| v.as_slice()),
                unassigned.len(),
                &stop,
            )
            .ok_or_else(|| AppError::conflict("Face grouping paused."))?;
            let mut relevant = std::collections::HashSet::new();
            let mut cached = Vec::new();
            let reuse = unassigned.len() <= MAX_CACHED_FACES && min_score >= 0.50 && margin <= 0.06;
            if incremental {
                for face in &unassigned {
                    if analysis_interrupted(&monitor, epoch) {
                        return Err(AppError::conflict("Face grouping paused."));
                    }
                    let selected = idx.flat().get_f32(face.vid).and_then(|v| {
                        profiles_for_face(
                            &v,
                            &existing_centroids,
                            known.candidates(&v),
                            &mut relevant,
                            reuse,
                        )
                    });
                    if reuse {
                        cached.push(selected);
                    }
                    if relevant.len() == existing_centroids.len() {
                        break;
                    }
                }
            }
            Ok((
                known,
                unassigned,
                existing_centroids,
                incremental.then(|| relevant.into_iter().collect::<Vec<_>>()),
                cached.into_iter(),
            ))
        })
        .await
        .map_err(|e| AppError::internal(e.to_string()))??;
    let samples = state
        .db
        .read(move |db| repo::people::sample_face_vector_ids_for(db, 6, relevant.as_deref()))
        .await?;
    let (matched_existing, prepared_clusters) = tokio::task::spawn_blocking(move || {
        let mut matched = Vec::new();
        let mut nodes = Vec::new();
        let mut by_vid = HashMap::new();
        let mut occupied = std::collections::HashSet::new();
        // Read representatives only for a borderline candidate. Six 512-float
        // samples per person can otherwise occupy hundreds of MiB in a large
        // library. Cap decoded sample storage at about 3 MiB per grouping pass.
        let mut loaded = HashMap::<String, Arc<[Vec<f32>]>>::new();
        let mut representatives = |id: &str| {
            let slots = samples.get(id)?;
            if slots.is_empty() {
                return None;
            }
            if let Some(rows) = loaded.get(id) {
                return Some(rows.clone());
            }
            let rows: Arc<[Vec<f32>]> = slots
                .iter()
                .filter_map(|&slot| faces_idx.flat().get_f32(slot))
                .collect();
            if loaded.len() >= 256 {
                loaded.clear();
            }
            loaded.insert(id.to_owned(), rows.clone());
            Some(rows)
        };
        for face in unassigned {
            let cached = cached_profiles.next().flatten();
            if grouping_interrupted(&host, epoch, incremental) {
                return None;
            }
            let Some(vec) = faces_idx.flat().get_f32(face.vid) else {
                continue;
            };
            let selected = cached.or_else(|| known.candidates(&vec));
            let candidates: Box<dyn Iterator<Item = &(String, Vec<f32>)> + '_> = match selected {
                Some(ids) => Box::new(ids.into_iter().map(|i| &existing_centroids[i])),
                None => Box::new(existing_centroids.iter()),
            };
            match match_with_limits(
                &vec,
                candidates.map(|(id, v)| (id.as_str(), v.as_slice())),
                &mut representatives,
                face.quality,
                min_score,
                margin,
            ) {
                FaceMatch::Existing(pid) => {
                    if occupied.insert((face.asset.clone(), pid.clone())) {
                        matched.push((face.id, pid));
                    }
                    continue;
                }
                FaceMatch::Ambiguous => continue,
                FaceMatch::Unknown => {}
            }
            if face.quality < MIN_SEED_FACE_QUALITY {
                continue;
            }
            nodes.push((face.vid, vec));
            by_vid.insert(face.vid, face);
        }
        // Release the known-person index and its decoded samples before building
        // the graph of unmatched faces. The two indexes can both be large.
        drop((
            known,
            existing_centroids,
            occupied,
            loaded,
            samples,
            cached_profiles,
        ));
        let mut prepared = Vec::new();
        if nodes.len() >= minimum {
            let photos: Vec<_> = nodes
                .iter()
                .map(|(vid, _)| by_vid[vid].asset.clone())
                .collect();
            let groups = cluster_faces_in_place_until(
                &mut nodes,
                Some(&photos),
                cluster_score,
                minimum,
                CW_SEED,
                &|| grouping_interrupted(&host, epoch, incremental),
            )?;
            drop(photos);
            let vecs: HashMap<_, _> = nodes.into_iter().collect();
            for group in groups {
                if grouping_interrupted(&host, epoch, incremental) {
                    return None;
                }
                let mut members = group
                    .iter()
                    .filter_map(|vid| by_vid.get(vid))
                    .collect::<Vec<_>>();
                members.sort_by(|a, b| b.quality.total_cmp(&a.quality));
                let mut assets = std::collections::HashSet::new();
                members.retain(|f| assets.insert(&f.asset));
                let samples = independent_samples(&members);
                if samples.len() < minimum {
                    continue;
                }
                let mut sum = vec![0.0; vecs[&members[0].vid].len()];
                let ids: Vec<_> = members.iter().map(|f| f.id.clone()).collect();
                for face in samples.into_iter().take(128) {
                    for (dst, x) in sum.iter_mut().zip(&vecs[&face.vid]) {
                        *dst += x * face.quality;
                    }
                }
                prepared.push((ids, encode_centroid_le(&l2_normalize(&sum))));
            }
        }
        Some((matched, prepared))
    })
    .await
    .map_err(|e| AppError::internal(format!("Face clustering failed: {e}")))?
    .ok_or_else(|| AppError::conflict("Face grouping paused."))?;

    if grouping_interrupted(state, epoch, incremental) {
        return Err(AppError::conflict("Face grouping paused."));
    }
    if matched_existing.is_empty() && prepared_clusters.is_empty() {
        return Ok(ClusterFacesResponse::default());
    }

    let now_ms = Utc::now().timestamp_millis();
    let faces_idx_recompute = Arc::clone(state.ai.faces_index());
    let monitor = state.clone();
    let applied = state.db.write(move |conn| {
        let tx=conn.transaction()?;
        if repo::people_history::revision(&tx)? != review_revision {
            return Ok(None);
        }
        let mut touched=std::collections::HashSet::new();
        let mut assigned=0;
        let mut created=0;
        for (i,(fid,pid)) in matched_existing.into_iter().enumerate() {
            if i % 64 == 0 && grouping_interrupted(&monitor,epoch,incremental) { return Ok(None); }
            if repo::people::attach_automatic_match(&tx,&fid,&pid,now_ms)? {
                assigned+=1;
                touched.insert(pid);
            }
        }
        for pid in touched {
            if grouping_interrupted(&monitor,epoch,incremental) { return Ok(None); }
            repo::people::touch_profile(&tx, &pid, now_ms)?;
            crate::routes::people::recompute_person_centroid(&tx,&faces_idx_recompute,&pid,now_ms)?;
        }
        for (ids,blob) in prepared_clusters {
            if grouping_interrupted(&monitor,epoch,incremental) { return Ok(None); }
            let mut valid=true;
            {
                let mut check=tx.prepare_cached("SELECT EXISTS (SELECT 1 FROM faces f JOIN assets a ON a.id=f.asset_id
                    WHERE f.id=?1 AND f.person_id IS NULL AND f.ignored=0 AND f.assigned_by!='manual'
                      AND a.deleted_at_ms IS NULL AND a.is_hidden=0)")?;
                for id in &ids {
                    if !check.query_row([id],|r|r.get::<_,bool>(0))? {valid=false;break;}
                }
            }
            if valid {
                repo::people::create_person_for_cluster(&tx,&ids,&blob,now_ms)?;
                created+=1;
                assigned+=ids.len() as u64;
            }
        }
        tx.commit()?;
        Ok(Some((assigned,created)))
    }).await?;
    let (faces_assigned, clusters_created) = applied.ok_or_else(|| {
        AppError::conflict("Face grouping was interrupted or People changed. Please try again.")
    })?;

    // New groups often turn out to be another angle of someone already known. Only new groups
    // can create new duplicates, so the all-pairs check is skipped when none were made, and
    // while analysis is running it is spread out (the worker forces it when a pass finishes).
    let people_merged = maybe_auto_merge_people(state, clusters_created > 0, false).await;

    Ok(ClusterFacesResponse {
        clusters_created,
        faces_assigned,
        people_merged,
    })
}

async fn cluster_if_pending(state: &Arc<AppState>) {
    use std::sync::atomic::Ordering;
    if !state.ai.pending_faces.load(Ordering::Acquire)
        || is_paused_by_power_or_throttle(state)
        || state
            .db
            .read(|db| Ok(repo::ai::get_ai_index_state(db)?.paused))
            .await
            .unwrap_or(true)
    {
        return;
    }
    if state.ai.pending_faces.swap(false, Ordering::AcqRel) {
        let result = group_faces(state, true).await;
        if let Err(err) = result {
            state.ai.pending_faces.store(true, Ordering::Release);
            tracing::warn!(error=?err,"Face grouping deferred");
        } else if state
            .db
            .write_bookkeeping(|db| {
                db.execute("DELETE FROM pending_face_groups", [])?;
                Ok(())
            })
            .await
            .is_err()
        {
            state.ai.pending_faces.store(true, Ordering::Release);
        }
    }
}

/// Spawns the cancellable Stage 2 AI background worker and 60s idle ORT session eviction sweep.
pub fn spawn_ai_background_tasks(state: Arc<AppState>) -> Vec<JoinHandle<()>> {
    let worker_state = Arc::clone(&state);
    let worker_task = tokio::spawn(async move {
        if worker_state
            .db
            .read(|db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pending_face_groups)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?)
            })
            .await
            .unwrap_or(false)
        {
            worker_state
                .ai
                .pending_faces
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let mut interval = tokio::time::interval(STAGE2_FALLBACK_POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut throttle_rx = worker_state.throttle_rx.clone();
        let mut was_active = throttle_rx.borrow().active;
        // Scanning an already indexed library for missing embeddings is
        // expensive. Preserve the fast wake path for imports, settings,
        // failed-decode retries, and writes which change the working set.
        let mut idle = None::<(u64, std::time::Instant)>;

        loop {
            tokio::select! {
                _ = worker_state.shutdown_token.cancelled() => break,
                _ = worker_state.ai.wake.notified() => {}
                _ = interval.tick() => {
                    if idle.is_some_and(|(generation,until)|
                        generation==worker_state.db.write_generation()
                        && std::time::Instant::now()<until)
                        && !worker_state.ai.pending_faces.load(std::sync::atomic::Ordering::Acquire)
                        && !worker_state.ai.auto_merge.lock().1
                    {continue;}
                }
                res = throttle_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    let active = throttle_rx.borrow_and_update().active;
                    let resumed = was_active && !active;
                    was_active = active;
                    if !resumed {
                        continue;
                    }
                }
            }

            if worker_state.shutdown_token.is_cancelled() {
                break;
            }

            idle = None;
            let mut processed_since_cluster = 0usize;
            let mut healthy = true;
            loop {
                if worker_state.shutdown_token.is_cancelled() {
                    break;
                }
                let power = *worker_state.power_rx.borrow();
                if is_paused_by_power_or_throttle(&worker_state) {
                    break;
                }
                let throttle = worker_state.throttle_rx.borrow().clone();
                let batch_size = if power.on_battery
                    || (throttle.active && throttle.reason.as_deref() == Some("high_cpu"))
                {
                    2
                } else {
                    16
                };
                let generation = worker_state.db.write_generation();
                match process_stage2_batch(&worker_state, batch_size).await {
                    Ok(0) => {
                        if !is_paused_by_power_or_throttle(&worker_state)
                            && generation == worker_state.db.write_generation()
                            && worker_state.ai.cursor.lock().is_none()
                        {
                            let limit = std::time::Instant::now() + Duration::from_secs(300);
                            idle = Some((
                                generation,
                                worker_state.ai.next_retry().unwrap_or(limit).min(limit),
                            ));
                        }
                        break;
                    }
                    Ok(n) => {
                        ANALYSING.store(true, std::sync::atomic::Ordering::Relaxed);
                        processed_since_cluster += n;
                        if processed_since_cluster >= GROUP_BATCH
                            && !is_paused_by_power_or_throttle(&worker_state)
                        {
                            let _guard = worker_state.ai.worker_lock.lock().await;
                            cluster_if_pending(&worker_state).await;
                            drop(_guard);
                            processed_since_cluster = 0;
                        }
                        if throttle.active && throttle.reason.as_deref() == Some("high_cpu") {
                            tokio::select! {
                                _ = worker_state.shutdown_token.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                            }
                        } else if power.on_battery {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        } else {
                            tokio::task::yield_now().await;
                        }
                    }
                    Err(err) => {
                        healthy = false;
                        tracing::warn!(error = %err, "stage2 AI background batch failed");
                        break;
                    }
                }
            }
            ANALYSING.store(false, std::sync::atomic::Ordering::Relaxed);
            if healthy
                && (processed_since_cluster > 0
                    || worker_state
                        .ai
                        .pending_faces
                        .load(std::sync::atomic::Ordering::Acquire)
                    || worker_state.ai.auto_merge.lock().1)
                && !worker_state.shutdown_token.is_cancelled()
                && !is_paused_by_power_or_throttle(&worker_state)
                && !worker_state
                    .db
                    .read(|conn| Ok(repo::ai::get_ai_index_state(conn)?.paused))
                    .await
                    .unwrap_or(true)
            {
                let _guard = worker_state.ai.worker_lock.lock().await;
                cluster_if_pending(&worker_state).await;
                // The pass is over: merge any groups that waited for the interval.
                maybe_auto_merge_people(&worker_state, false, true).await;
            }
        }
    });

    // Once per start, after the library has opened: merge people who are clearly the same
    // (catches groups made before the current matching rules, without waiting for new photos).
    let merge_state = Arc::clone(&state);
    let startup_merge_task = tokio::spawn(async move {
        tokio::select! {
            _ = merge_state.shutdown_token.cancelled() => return,
            _ = tokio::time::sleep(STARTUP_PEOPLE_MERGE_DELAY) => {}
        }
        let _guard = merge_state.ai.worker_lock.lock().await;
        if !merge_state.resources.policy.read().auto_merge
            || is_paused_by_power_or_throttle(&merge_state)
            || merge_state
                .db
                .read(|conn| Ok(repo::ai::get_ai_index_state(conn)?.paused))
                .await
                .unwrap_or(true)
        {
            return;
        }
        if let Err(err) = crate::routes::insights::auto_merge_people(&merge_state).await {
            tracing::warn!(error = ?err, "startup people merge failed");
        }
    });

    let evict_state = Arc::clone(&state);
    let eviction_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(ORT_EVICT_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate t=0 tick
        interval.tick().await;

        loop {
            tokio::select! {
                _ = evict_state.shutdown_token.cancelled() => break,
                _ = interval.tick() => {
                    let idle_unload_secs = evict_state
                        .db
                        .read(|conn| Ok(repo::ai::get_ai_index_state(conn)?.idle_unload_secs))
                        .await
                        .unwrap_or(300);
                    let idle_unload_secs = if fullscreen_active(&evict_state) {
                        if idle_unload_secs == 0 { 30 } else { idle_unload_secs.min(30) }
                    } else {
                        idle_unload_secs
                    };
                    if idle_unload_secs > 0 {
                        let max_idle = Duration::from_secs(idle_unload_secs);
                        let ai = evict_state.ai.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            ai.evict_idle_graphs(max_idle,false);
                            ai.pipeline().ort.evict_idle_sessions(max_idle)
                        }).await;
                    }
                }
            }
        }
    });

    let chat_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = state.shutdown_token.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            state.resources.expire_previews();
            if let Some(_guard) = state.resources.take_hidden_release() {
                if let Err(err) = crate::routes::chat::release(&state, true).await {
                    tracing::warn!(error = ?err, "deferred desktop model release failed");
                }
                continue;
            }
            let fullscreen = fullscreen_active(&state);
            if (state.ai.pipeline().chat.is_loaded()
                || state.resources.text_release_due(fullscreen)
                || state
                    .ai
                    .graph_release_due(state.resources.idle_timeout(fullscreen)))
                && !state.resources.busy()
            {
                let st = state.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    st.resources.idle_evict(st.ai.pipeline(), fullscreen);
                    if !st.resources.busy() {
                        st.ai
                            .evict_idle_graphs(st.resources.idle_timeout(fullscreen), true);
                    }
                })
                .await;
            }
        }
    });
    vec![worker_task, startup_merge_task, eviction_task, chat_task]
}
