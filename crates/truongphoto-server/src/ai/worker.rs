use super::coordinator::VisionRequeue;
use crate::error::AppError;
use crate::ingest::cache_mgr::safe_join_no_symlinks;
use crate::state::AppState;
use chrono::Utc;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use truongphoto_ai::{
    chinese_whispers_cluster_in_photos, chinese_whispers_cluster_indexed_in_photos,
    cosine_similarity, decode_centroid_le, encode_centroid_le, is_keyframe_timeout, l2_normalize,
    match_face_to_centroids, sample_video_keyframes, update_running_centroid, vote_face_neighbours,
    AiError, DetectedFace, FaceNeighbour, HybridVectorIndex, OcrResult, SampledKeyframe,
    DEFAULT_CW_SIM_THRESHOLD, DEFAULT_FACE_MATCH_THRESHOLD, MAX_AUTO_TAGS, MIN_SEED_FACE_QUALITY,
    NEIGHBOUR_VOTE_K,
};
use truongphoto_core::{
    AiQueueStats, AiTier, AssetFileView, AssetKind, AssetSummary, ClusterFacesResponse, FileRole,
    FolderRecord, JobStatus, OcrQuality, RbacScope, WsServerEvent,
};
use truongphoto_db::repo;
use truongphoto_media::decode::{decode_image_max_edge, decode_image_to_srgb};
use truongphoto_media::video::video_capabilities;
use uuid::Uuid;

const CW_SEED: u64 = 0x5452_554f_4e47_3230;
/// A new person is only created from at least this many similar good-quality faces; pairs of
/// look-alike shots were the main source of duplicate two-face "people".
const MIN_NEW_PERSON_FACES: usize = 3;
/// While photos are being analysed, people are re-checked for automatic merges at most this
/// often (the check compares every pair of people and briefly uses all cores).
const AUTO_MERGE_MIN_INTERVAL: Duration = Duration::from_secs(300);

/// When the last automatic people merge ran, and whether new groups have appeared since.
static AUTO_MERGE_STATE: parking_lot::Mutex<(Option<std::time::Instant>, bool)> =
    parking_lot::Mutex::new((None, false));

/// Runs the automatic people merge if new groups appeared and it hasn't run recently (or
/// `force` is set and new groups are waiting).
pub(crate) async fn maybe_auto_merge_people(
    state: &Arc<AppState>,
    new_groups: bool,
    force: bool,
) -> u64 {
    let due = {
        let mut guard = AUTO_MERGE_STATE.lock();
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
/// While photos are being analysed, faces are grouped into people after this many photos or
/// this long, whichever comes first (and always when analysis finishes).
const CLUSTERING_EVERY_PHOTOS: usize = 1000;
const CLUSTERING_EVERY: Duration = Duration::from_secs(300);
const ORT_EVICT_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Idle time after which AI models are unloaded while a full-screen app runs.
const FULLSCREEN_UNLOAD_SECS: u64 = 30;

type PersonCentroidCache = Arc<Mutex<Vec<(String, u64, Vec<f32>)>>>;

/// Each face-grouping run gives the nearest-faces vote to at most this many of the newest
/// unassigned faces (older ones were voted on when found; the rest use the average face only),
/// so a library with many unknown faces doesn't make every run slow.
const CLUSTERING_VOTE_MAX_FACES: usize = 2000;

/// A face near the face being matched: `(person_id, quality, similarity)`; `person_id` is
/// `None` for an unassigned face, `quality` is `None` for faces from before quality scoring.
type NearFace = (Option<String>, Option<f32>, f32);

/// Which known person a face belongs to: the person most of its nearest faces belong to
/// (`neighbours`, closest first; see [`vote_face_neighbours`]), else the person whose average
/// face it matches. Never someone already in the same photo (`photo_people`). The same rule is
/// used for new photos and when unassigned faces are matched again.
fn match_face_to_person(
    embedding: &[f32],
    neighbours: &[NearFace],
    centroids: &[(String, Vec<f32>)],
    photo_people: &HashSet<String>,
) -> Option<String> {
    let votes: Vec<FaceNeighbour<'_>> = neighbours
        .iter()
        .take(NEIGHBOUR_VOTE_K)
        .map(|(person_id, quality, similarity)| {
            FaceNeighbour::new(
                person_id.as_deref(),
                *quality,
                *similarity,
                person_id.as_ref().is_some_and(|p| photo_people.contains(p)),
            )
        })
        .collect();
    let centroid_similarity = |pid: &str| {
        centroids
            .iter()
            .find(|(id, _)| id == pid)
            .map(|(_, c)| cosine_similarity(embedding, c))
    };
    if let Some(pid) = vote_face_neighbours(&votes, centroid_similarity) {
        return Some(pid.to_string());
    }
    match_face_to_centroids(embedding, centroids, DEFAULT_FACE_MATCH_THRESHOLD)
        .map(|(pid, _)| pid)
        .filter(|pid| !photo_people.contains(pid))
}

/// Nearest faces for each of `queries`, closest first (assigned and unassigned: unassigned
/// faces compete in the vote as unknown). Empty lists when the index or database can't be read
/// (matching then falls back to average faces).
async fn nearest_faces(
    state: &Arc<AppState>,
    faces_idx: &Arc<HybridVectorIndex>,
    queries: Vec<Vec<f32>>,
) -> Vec<Vec<NearFace>> {
    let n = queries.len();
    let idx = Arc::clone(faces_idx);
    let hits: Vec<Vec<(u32, f32)>> = tokio::task::spawn_blocking(move || {
        let _background = truongphoto_core::process::background_priority();
        let count = u32::try_from(idx.flat_count()).unwrap_or(u32::MAX);
        let mut all = roaring::RoaringBitmap::new();
        all.insert_range(0..count);
        // Faces on deleted or hidden photos are also returned and dropped, so look further.
        queries
            .iter()
            .map(|q| {
                idx.search_hybrid(q, &all, NEIGHBOUR_VOTE_K * 2)
                    .map(|(hits, _)| hits)
                    .unwrap_or_default()
            })
            .collect()
    })
    .await
    .unwrap_or_else(|_| vec![Vec::new(); n]);

    let mut vids: Vec<u32> = hits.iter().flatten().map(|&(vid, _)| vid).collect();
    vids.sort_unstable();
    vids.dedup();
    if vids.is_empty() {
        return vec![Vec::new(); hits.len()];
    }
    let owners = state
        .db
        .read(move |conn| repo::ai::face_owners_for_vector_ids(conn, &vids))
        .await
        .unwrap_or_default();
    hits.into_iter()
        .map(|list| {
            list.into_iter()
                .filter_map(|(vid, sim)| {
                    owners
                        .get(&vid)
                        .map(|(pid, _, quality)| (pid.clone(), *quality, sim))
                })
                .take(NEIGHBOUR_VOTE_K)
                .collect()
        })
        .collect()
}

fn select_ai_source_file<'a>(
    summary: &AssetSummary,
    files: &'a [AssetFileView],
) -> Option<&'a AssetFileView> {
    if summary.kind == AssetKind::RawJpgStack {
        files
            .iter()
            .find(|f| f.file_role == FileRole::JpegCompanion && !f.is_missing)
            .or_else(|| {
                files
                    .iter()
                    .find(|f| f.file_role == FileRole::Raw && !f.is_missing)
            })
            .or_else(|| files.iter().find(|f| !f.is_missing))
    } else {
        files
            .iter()
            .find(|f| f.file_role == FileRole::Primary && !f.is_missing)
            .or_else(|| files.iter().find(|f| !f.is_missing))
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

/// [`resolve_source_path`] off the async threads: a sleeping drive can take seconds to answer.
async fn resolve_source_path_async(folder: &FolderRecord, file: &AssetFileView) -> Option<PathBuf> {
    let (folder, file) = (folder.clone(), file.clone());
    tokio::task::spawn_blocking(move || resolve_source_path(&folder, &file))
        .await
        .ok()
        .flatten()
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
) -> Result<Vec<SampledKeyframe>, String> {
    if max_frames == 0 {
        return Ok(Vec::new());
    }
    let Some(ffmpeg) = video_capabilities().ffmpeg_path.clone() else {
        return Err("ffmpeg binary not found".to_string());
    };
    let tmp_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let pattern = tmp_dir.path().join("kf_%03d.jpg");

    let mut cmd = std::process::Command::new(&ffmpeg);
    truongphoto_media::video::hide_console_window(&mut cmd);
    let filter = format!(
        "select='if(isnan(prev_selected_t),1,gt(scene,0.3)*gte(t-prev_selected_t,5)+gte(t-prev_selected_t,30))',{},showinfo",
        truongphoto_ai::KEYFRAME_SCALE_FILTER
    );
    cmd.args(["-hide_banner", "-loglevel", "info", "-i"])
        .arg(video_path)
        .args(["-vf", filter.as_str(), "-fps_mode", "vfr", "-frames:v"])
        .arg(max_frames.to_string())
        .arg(&pattern);
    let output =
        truongphoto_core::process::run_command_with_timeout(&mut cmd, Duration::from_secs(300))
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
        return Ok(Vec::new());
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

    let mut keyframes = Vec::with_capacity(frame_paths.len());
    for (path, timestamp_ms) in frame_paths.into_iter().zip(pts_ms.into_iter()) {
        let img = downscale_max_side(
            decode_image_to_srgb(&path).map_err(|e| e.to_string())?,
            1600,
        );
        keyframes.push(SampledKeyframe {
            timestamp_ms,
            image: img,
        });
    }
    Ok(keyframes)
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

fn cached_preview_path(cache_dir: &Path, asset_id: &str) -> Option<PathBuf> {
    if asset_id.len() < 2 {
        return None;
    }
    let p0 = &asset_id[..2];
    let candidate = cache_dir
        .join("previews")
        .join(p0)
        .join(format!("{asset_id}.webp"));
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

/// Why a photo or video couldn't be decoded for analysis.
struct DecodeError {
    message: String,
    /// The file couldn't be read (or reading it timed out, as on a sleeping or slow drive): try
    /// again later, never give up on it. Otherwise the file was read but couldn't be decoded.
    unreachable: bool,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Whether the start of the file can be read right now.
fn file_is_readable(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut buf))
        .is_ok_and(|n| n > 0)
}

fn decode_frames_for_asset(
    kind: AssetKind,
    src_path: &Path,
    preview_path: Option<&Path>,
    video_max_frames: u32,
) -> Result<Vec<SampledKeyframe>, DecodeError> {
    let failed = |message: String, timed_out: bool| DecodeError {
        message,
        unreachable: timed_out || !file_is_readable(src_path),
    };
    if kind == AssetKind::Video {
        let mut timed_out = false;
        match sample_video_keyframes(src_path, video_max_frames) {
            Ok(mut kfs) if !kfs.is_empty() => {
                for kf in &mut kfs {
                    kf.image = downscale_max_side(std::mem::take(&mut kf.image), 1600);
                }
                return Ok(kfs);
            }
            Ok(_) => {}
            Err(err) => timed_out = is_keyframe_timeout(&err),
        }
        // A pass that ran out of time would only time out again: go straight to the poster.
        if !timed_out {
            if let Ok(kfs) = sample_video_keyframes_fps_mode(src_path, video_max_frames) {
                if !kfs.is_empty() {
                    return Ok(kfs);
                }
            }
        }
        let poster = downscale_max_side(
            decode_image_to_srgb(src_path).map_err(|e| failed(e.to_string(), timed_out))?,
            1600,
        );
        return Ok(vec![SampledKeyframe {
            timestamp_ms: 0,
            image: poster,
        }]);
    }

    // Prefer an already-cached 2048px preview; otherwise decode at the 1600px working size
    // (embedded RAW previews from the file head, fast area reduction for large JPEGs).
    let img = match preview_path.and_then(|p| decode_image_to_srgb(p).ok()) {
        Some(cached) => downscale_max_side(cached, 1600),
        None => {
            decode_image_max_edge(src_path, 1600)
                .map_err(|e| failed(e.to_string(), false))?
                .0
        }
    };
    Ok(vec![SampledKeyframe {
        timestamp_ms: 0,
        image: img,
    }])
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
    vision_reused: bool,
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

fn is_paused_by_power_or_throttle(state: &AppState) -> bool {
    if state.power_rx.borrow().sleeping {
        return true;
    }
    let throttle = state.throttle_rx.borrow();
    // A full-screen game or video pauses AI work: it uses the same GPU and memory.
    throttle.active
        && matches!(
            throttle.reason.as_deref(),
            Some("sleep") | Some("battery") | Some("fullscreen")
        )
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

    // New photos are analysed first, even while a Smart Search quality switch is running; the
    // switch only works on the library once nothing new is waiting.
    let processed = process_active_stage2_batch(
        state,
        active_tier,
        ai_state.ocr_quality,
        settings.video_max_frames,
        &cache_dir,
        max_assets,
    )
    .await?;
    if processed > 0 {
        return Ok(processed);
    }

    if let Some(staging_tier) = staging_vision_tier {
        // Nothing to do until the chosen quality's model is installed.
        if !state.ai.pipeline().vision.is_tier_available(staging_tier) {
            return Ok(0);
        }
        return process_staging_tier_batch(
            state,
            active_tier,
            staging_tier,
            settings.video_max_frames,
            &cache_dir,
            max_assets,
        )
        .await;
    }

    Ok(0)
}

/// Queue counters, reused while nothing in the database has changed (the AI dashboard polls
/// them every few seconds, and each count scans the whole library), and while analysis runs
/// for up to 30 seconds (every batch changes the database).
pub(crate) async fn ai_queue_stats(
    state: &AppState,
    active: AiTier,
    staging: Option<AiTier>,
) -> truongphoto_db::DbResult<AiQueueStats> {
    ai_queue_stats_with(state, active, staging, is_analysing()).await
}

/// [`ai_queue_stats`]; `allow_recent` reuses counters from the last 30 seconds.
async fn ai_queue_stats_with(
    state: &AppState,
    active: AiTier,
    staging: Option<AiTier>,
    allow_recent: bool,
) -> truongphoto_db::DbResult<AiQueueStats> {
    let generation = state.db.any_generation();
    if let Some(hit) = state
        .ai
        .cached_queue_stats(generation, active, staging, allow_recent)
    {
        return Ok(hit);
    }
    let stats = state
        .db
        .read(move |conn| repo::ai::count_ai_queue_stats(conn, active, staging))
        .await?;
    state
        .ai
        .store_queue_stats(generation, active, staging, stats);
    Ok(stats)
}

/// Records a failed decode of `asset_id`; after a few failures (spread over about 20 minutes)
/// the photo is given up on, so it stops counting as left to analyse. A file that couldn't be
/// reached (`unreachable`) is only retried later.
async fn note_decode_failure(state: &AppState, asset_id: &str, unreachable: bool) {
    if unreachable {
        state.ai.record_unreachable(asset_id);
        return;
    }
    if state.ai.record_decode_failure(asset_id) < super::coordinator::DECODE_GIVE_UP_FAILURES {
        return;
    }
    let aid = asset_id.to_string();
    let now_ms = Utc::now().timestamp_millis();
    match state
        .db
        .write(move |conn| repo::ai::mark_asset_ai_skipped(conn, &aid, now_ms))
        .await
    {
        Ok(()) => tracing::info!(asset_id, "photo could not be decoded; skipping AI analysis"),
        Err(err) => tracing::warn!(asset_id, error = %err, "failed to mark photo as skipped"),
    }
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

/// Opens `tier`'s Smart Search vector index. The first time in this process, vector files left
/// from an earlier switch away from the tier (they can't be deleted while open on Windows) are
/// deleted first when the database has no embeddings for it, so stale vectors don't crowd new
/// ones out of search.
async fn open_vision_index(
    state: &Arc<AppState>,
    tier: AiTier,
) -> Result<Arc<HybridVectorIndex>, anyhow::Error> {
    if !state.ai.is_vision_index_open(tier) {
        let has_rows = state
            .db
            .read(move |conn| repo::ai::tier_has_vision_embeddings(conn, tier))
            .await?;
        if !has_rows {
            state.ai.discard_vision_index(tier);
        }
    }
    Ok(state.ai.vision_index(tier)?)
}

async fn process_staging_tier_batch(
    state: &Arc<AppState>,
    active_tier: AiTier,
    staging_tier: AiTier,
    video_max_frames: u32,
    cache_dir: &Path,
    max_assets: usize,
) -> Result<usize, anyhow::Error> {
    let backed_off_count = state.ai.decode_backoff_len();
    let fetch_limit = max_assets
        .saturating_add(backed_off_count)
        .saturating_mul(2)
        .clamp(32, 4096);
    let raw_asset_ids = state
        .db
        .read(move |conn| {
            repo::ai::list_assets_needing_staging_tier(conn, staging_tier, fetch_limit)
        })
        .await?;
    let queue_stats = ai_queue_stats(state, active_tier, Some(staging_tier)).await?;

    let asset_ids: Vec<String> = raw_asset_ids
        .into_iter()
        .filter(|id| !state.ai.is_decode_backed_off(id))
        .take(max_assets)
        .collect();

    let mut processed = 0usize;
    let total_staging = queue_stats.staging_remaining;
    let mut engine_unavailable = false;

    if !asset_ids.is_empty() {
        let staging_idx = open_vision_index(state, staging_tier).await?;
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
            let asset_opt = state
                .db
                .read(move |conn| {
                    repo::assets::get_asset_with_files(conn, &RbacScope::AdminAll, &aid_lookup)
                })
                .await?;

            let Some((summary, files, folder, _)) = asset_opt else {
                continue;
            };
            let Some(src_file) = select_ai_source_file(&summary, &files) else {
                continue;
            };
            let Some(src_path) = resolve_source_path_async(&folder, src_file).await else {
                // The file is unreachable right now (not a bad file): back off, never give up.
                state.ai.record_unreachable(&asset_id);
                continue;
            };

            let pipe = Arc::clone(&pipeline);
            let kind = summary.kind;
            let preview_path = cached_preview_path(cache_dir, &asset_id);
            enum StagingInferOutcome {
                Ready(Vec<(i64, Vec<f32>)>, Vec<(String, f64)>),
                /// Not decoded; `true` when the file couldn't be reached.
                DecodeSkipped(bool),
                EngineUnavailable,
            }
            let inferred = tokio::task::spawn_blocking(move || {
                let _background = truongphoto_core::process::background_priority();
                let frames = match decode_frames_for_asset(
                    kind,
                    &src_path,
                    preview_path.as_deref(),
                    video_max_frames,
                ) {
                    Ok(f) => f,
                    Err(err) => {
                        tracing::debug!(path = %src_path.display(), error = %err, "stage2 staging decode skipped");
                        return Ok::<_, AiError>(StagingInferOutcome::DecodeSkipped(
                            err.unreachable,
                        ));
                    }
                };
                let mut vecs = Vec::with_capacity(frames.len());
                let mut seen_ts = std::collections::HashSet::with_capacity(frames.len());
                for kf in frames {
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
                    if let Ok(scored) = pipe.vision.score_zero_shot_tags(staging_tier, vec) {
                        raw_tags.extend(scored);
                    }
                }
                let tags = merge_zero_shot_tags(raw_tags);
                Ok(StagingInferOutcome::Ready(vecs, tags))
            })
            .await??;

            let (vision_vecs, staging_tags) = match inferred {
                StagingInferOutcome::Ready(v, tags) => {
                    state.ai.clear_decode_failure(&asset_id);
                    (v, tags)
                }
                StagingInferOutcome::DecodeSkipped(unreachable) => {
                    note_decode_failure(state, &asset_id, unreachable).await;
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
            type StagingOutbox = (Vec<u32>, Vec<(u32, Vec<f32>)>);
            let outbox: Arc<Mutex<Option<StagingOutbox>>> = Arc::new(Mutex::new(None));
            let outbox_tx = Arc::clone(&outbox);
            state
                .db
                .write_batched_ai(move |tx| {
                    let old_ids =
                        repo::ai::list_vector_ids_for_asset(tx, staging_tier, &aid_write)?;
                    repo::ai::delete_vision_embeddings_for_asset(tx, staging_tier, &aid_write)?;
                    let mut next_vid = repo::ai::allocate_next_vision_vector_id(tx, staging_tier)?
                        .max(min_next_vid);
                    let mut assigned = Vec::with_capacity(vision_vecs.len());
                    for (ts_ms, vec) in vision_vecs {
                        repo::ai::upsert_vision_embedding(
                            tx,
                            staging_tier,
                            next_vid,
                            &aid_write,
                            ts_ms,
                            now_ms,
                        )?;
                        assigned.push((next_vid, vec));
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
                    *outbox_tx.lock() = Some((old_ids, assigned));
                    Ok(())
                })
                .await?;

            // Apply vector index mutations only after SQLite commits, off the db-writer thread.
            let taken = outbox.lock().take();
            if let Some((old_ids, assigned_vecs)) = taken {
                let idx_clone = Arc::clone(&staging_idx);
                tokio::task::spawn_blocking(move || -> Result<(), AiError> {
                    for old_id in old_ids {
                        let _ = idx_clone.mark_deleted(old_id);
                    }
                    for (vid, vec) in assigned_vecs {
                        idx_clone.add(vid, &vec)?;
                    }
                    Ok(())
                })
                .await??;
            }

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

    let mut stats_now = ai_queue_stats(state, active_tier, Some(staging_tier)).await?;
    if stats_now.staging_remaining <= 512 {
        // Near the end: decide on the cutover from current counts, not ones up to 30 s old.
        stats_now = ai_queue_stats_with(state, active_tier, Some(staging_tier), false).await?;
    }
    let remaining_now = state
        .db
        .read(move |conn| {
            let stats = stats_now;
            let rem_ids = if stats.staging_remaining > 0 && stats.staging_remaining <= 512 {
                repo::ai::list_assets_needing_staging_tier(
                    conn,
                    staging_tier,
                    stats.staging_remaining as usize,
                )?
            } else {
                Vec::new()
            };
            Ok((stats.staging_remaining, rem_ids))
        })
        .await?;

    let all_remaining_unindexable = !engine_unavailable
        && remaining_now.0 > 0
        && !remaining_now.1.is_empty()
        && remaining_now.1.len() as u64 == remaining_now.0
        && remaining_now.1.iter().all(|id| {
            state.ai.decode_failure_count(id) >= super::coordinator::DECODE_GIVE_UP_FAILURES
        });

    let staging_model_ready = state.ai.pipeline().vision.is_tier_available(staging_tier);

    if staging_model_ready && (remaining_now.0 == 0 || all_remaining_unindexable) {
        // Persist/compact the staging HNSW base index before cutting over so the new active tier
        // immediately survives restarts and serves HNSW queries cleanly.
        if let Ok(staging_idx) = state.ai.vision_index(staging_tier) {
            if staging_idx.delta_len() > 0 {
                let idx_compact = Arc::clone(&staging_idx);
                let _ = tokio::task::spawn_blocking(move || idx_compact.compact_and_swap()).await;
            }
        }
        let now_ms = Utc::now().timestamp_millis();
        let updated = state
            .db
            .write(move |conn| repo::ai::commit_vision_tier_cutover(conn, staging_tier, now_ms))
            .await?;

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
        discard_old_vision_tier(state, active_tier).await;
    }

    Ok(processed)
}

/// Deletes the Smart Search vectors of `old_tier` once every photo has moved to the new tier
/// (they were kept only so search worked during the switch).
async fn discard_old_vision_tier(state: &Arc<AppState>, old_tier: AiTier) {
    match state
        .db
        .write(move |conn| repo::ai::delete_vision_embeddings_for_tier(conn, old_tier))
        .await
    {
        Ok(removed) => {
            state.ai.discard_vision_index(old_tier);
            tracing::info!(
                removed,
                tier = old_tier.as_str(),
                "deleted the previous Smart Search vectors"
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, tier = old_tier.as_str(), "could not delete old vectors");
        }
    }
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
    let backed_off_count = state.ai.decode_backoff_len();
    let fetch_limit = max_assets
        .saturating_add(backed_off_count)
        .saturating_mul(2)
        .clamp(32, 4096);
    // With no AI model installed there is nothing to compute: don't decode photos for nothing.
    let pipeline = Arc::clone(state.ai.pipeline());
    let vision_installed = pipeline.vision.is_tier_available(active_tier);
    if !vision_installed && !pipeline.faces.is_available() && !pipeline.ocr.is_available() {
        return Ok(0);
    }
    if vision_installed {
        requeue_missing_vision_if_due(state, active_tier).await?;
    }
    // Cheap check first; the counters and people are only loaded when there is work.
    let raw_asset_ids = state
        .db
        .read(move |conn| repo::ai::list_assets_needing_stage2(conn, fetch_limit))
        .await?;

    let asset_ids: Vec<String> = raw_asset_ids
        .into_iter()
        .filter(|id| !state.ai.is_decode_backed_off(id))
        .take(max_assets)
        .collect();

    if asset_ids.is_empty() {
        return Ok(0);
    }

    let raw_centroids = state.db.read(repo::ai::list_person_centroids).await?;
    let queue_stats = ai_queue_stats(state, active_tier, None).await?;

    let centroids: PersonCentroidCache = Arc::new(Mutex::new(
        raw_centroids
            .into_iter()
            .filter_map(|(pid, count, blob)| decode_centroid_le(&blob).map(|vec| (pid, count, vec)))
            .collect(),
    ));

    let vision_idx = open_vision_index(state, active_tier).await?;
    let faces_idx = Arc::clone(state.ai.faces_index());
    let total_pending = queue_stats.pending_assets;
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
        let (asset_opt, has_existing_vision, has_existing_faces, has_existing_ocr) = state
            .db
            .read(move |conn| {
                let asset =
                    repo::assets::get_asset_with_files(conn, &RbacScope::AdminAll, &aid_lookup)?;
                let vision_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM vision_embeddings WHERE model_tier = ?1 AND asset_id = ?2",
                    truongphoto_db::rusqlite::params![active_tier.as_str(), &aid_lookup],
                    |row| row.get(0),
                )?;
                let face_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM faces WHERE asset_id = ?1",
                    truongphoto_db::rusqlite::params![&aid_lookup],
                    |row| row.get(0),
                )?;
                // Text read by the other Text in Photos model does not count, so switching
                // quality re-reads it (the old text stays searchable until replaced).
                let ocr_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM ocr_documents WHERE asset_id = ?1 AND model_id = ?2",
                    truongphoto_db::rusqlite::params![
                        &aid_lookup,
                        ocr_quality.document_model_id()
                    ],
                    |row| row.get(0),
                )?;
                Ok((asset, vision_count > 0, face_count > 0, ocr_count > 0))
            })
            .await?;

        let Some((summary, files, folder, _)) = asset_opt else {
            continue;
        };
        let Some(src_file) = select_ai_source_file(&summary, &files) else {
            continue;
        };
        let Some(src_path) = resolve_source_path_async(&folder, src_file).await else {
            // The file is unreachable right now (not a bad file): back off, never give up.
            state.ai.record_unreachable(&asset_id);
            continue;
        };

        let pipe = Arc::clone(&pipeline);
        let kind = summary.kind;
        let preview_path = cached_preview_path(cache_dir, &asset_id);
        let inferred = tokio::task::spawn_blocking(move || {
            let frames = match decode_frames_for_asset(
                kind,
                &src_path,
                preview_path.as_deref(),
                video_max_frames,
            ) {
                Ok(f) => f,
                Err(err) => {
                    tracing::debug!(path = %src_path.display(), error = %err, "stage2 decode skipped");
                    return Ok::<_, AiError>(Err(err.unreachable));
                }
            };
            if frames.is_empty() {
                return Ok(Err(false));
            }

            // Overlap CPU vision inference with hardware-accelerated (CoreML/DirectML) face + OCR inference.
            // Skip redundant SigLIP2 vision inference when embeddings for `active_tier` already exist
            // (e.g. after installing Face or OCR models on an already vision-indexed library).
            let (vision_res, ((faces, faces_engine_ok), (ocr, ocr_engine_ok, ocr_completed))) =
                std::thread::scope(|s| {
                    let vision_handle = s.spawn(|| {
                        if has_existing_vision {
                            return Ok((Vec::new(), Vec::new(), true, true));
                        }
                        let mut vision_vecs = Vec::with_capacity(frames.len());
                        let mut raw_tags = Vec::new();
                        let mut vision_ok = true;

                        for kf in &frames {
                            match pipe.vision.embed_image(active_tier, &kf.image) {
                                Ok(vec) => {
                                    if let Ok(scored) =
                                        pipe.vision.score_zero_shot_tags(active_tier, &vec)
                                    {
                                        raw_tags.extend(scored);
                                    }
                                    vision_vecs.push((kf.timestamp_ms, vec));
                                }
                                Err(e) if is_unavailable_engine_err(&e) => {
                                    vision_ok = false;
                                    break;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Ok((vision_vecs, raw_tags, vision_ok, false))
                    });

                    let primary_img = &frames[0].image;
                    let (faces, faces_engine_ok) = if has_existing_faces {
                        (Vec::new(), true)
                    } else {
                        match pipe.faces.detect_and_embed(primary_img) {
                            Ok(detected) => (detected, true),
                            Err(e) if is_unavailable_engine_err(&e) => (Vec::new(), false),
                            Err(e) => {
                                tracing::debug!(error = %e, "face detection skipped for asset");
                                (Vec::new(), true)
                            }
                        }
                    };

                    let (ocr, ocr_engine_ok, ocr_completed) = if has_existing_ocr {
                        (None, true, false)
                    } else {
                        match pipe.ocr.recognize(primary_img) {
                            Ok(res) if res.full_text.trim().chars().count() >= 2 => {
                                (Some(res), true, true)
                            }
                            Ok(_) => (None, true, true),
                            Err(e) if is_unavailable_engine_err(&e) => (None, false, false),
                            Err(e) => {
                                tracing::debug!(error = %e, "OCR skipped for asset");
                                (None, true, false)
                            }
                        }
                    };

                    let vision_out = vision_handle.join().map_err(|_| {
                        AiError::Ort("vision inference worker thread panicked".into())
                    })?;
                    Ok::<_, AiError>((
                        vision_out?,
                        ((faces, faces_engine_ok), (ocr, ocr_engine_ok, ocr_completed)),
                    ))
                })?;

            let (vision_vecs, raw_tags, vision_ok, vision_reused) = vision_res;
            let (img_w, img_h) = frames[0].image.dimensions();
            let face_qualities = faces.iter().map(|f| f.quality(img_w, img_h)).collect();

            Ok(Ok(InferredAssetData {
                vision_vecs,
                vision_ok,
                vision_reused,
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

        let data = match inferred {
            Ok(data) => data,
            Err(unreachable) => {
                note_decode_failure(state, &asset_id, unreachable).await;
                continue;
            }
        };
        state.ai.clear_decode_failure(&asset_id);

        if !data.vision_ok && !data.faces_engine_ok && !data.ocr_engine_ok {
            // No AI models available yet; avoid spinning through the remaining queue.
            break;
        }

        // When Vision is absent but Face/OCR engines ARE installed, mark `ai_stage = 2` so we
        // don't spin re-decoding the same batch every 15s (installing a Vision model later resets
        // or triggers staging re-index).
        let mark_stage2 = data.vision_ok || data.faces_engine_ok || data.ocr_engine_ok;
        let vision_reused = data.vision_reused;
        if !vision_reused {
            state.ai.vision_requeue.lock().note_vision(data.vision_ok);
        }
        let min_vision_vid = u32::try_from(vision_idx.flat_count()).unwrap_or(u32::MAX);
        let min_face_vid = u32::try_from(faces_idx.flat_count()).unwrap_or(u32::MAX);
        let mut local_centroids = if !data.faces.is_empty() {
            centroids.lock().clone()
        } else {
            Vec::new()
        };
        let has_faces = !data.faces.is_empty();
        let face_neighbours = if has_faces {
            let queries = data.faces.iter().map(|f| f.embedding.clone()).collect();
            nearest_faces(state, &faces_idx, queries).await
        } else {
            Vec::new()
        };
        let aid_write = asset_id.clone();
        let now_ms = Utc::now().timestamp_millis();

        type Stage2Outbox = (
            Vec<u32>,
            Vec<(u32, Vec<f32>)>,
            Vec<(u32, Vec<f32>)>,
            Vec<(String, u64, Vec<f32>)>,
        );
        let outbox: Arc<Mutex<Option<Stage2Outbox>>> = Arc::new(Mutex::new(None));
        let outbox_tx = Arc::clone(&outbox);

        state
            .db
            .write_batched_ai(move |tx| {
                let mut old_vision_ids = Vec::new();
                let mut assigned_vision = Vec::new();
                if data.vision_ok && !vision_reused {
                    old_vision_ids =
                        repo::ai::list_vector_ids_for_asset(tx, active_tier, &aid_write)?;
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
                        assigned_vision.push((next_vid, vec));
                        next_vid = next_vid.saturating_add(1);
                    }
                    repo::ai::insert_ai_tags_ignoring_rejected(
                        tx,
                        &aid_write,
                        &data.tags,
                        active_tier.vision_model_id(),
                        now_ms,
                    )?;
                }

                let mut assigned_faces = Vec::new();
                if !data.faces.is_empty() {
                    let mut next_fvid =
                        repo::ai::allocate_next_face_vector_id(tx)?.max(min_face_vid);
                    // People already given a face in this photo.
                    let mut photo_people: HashSet<String> = HashSet::new();
                    for (i, (face, quality)) in
                        data.faces.into_iter().zip(data.face_qualities).enumerate()
                    {
                        let pairs: Vec<(String, Vec<f32>)> = local_centroids
                            .iter()
                            .map(|(pid, _, vec)| (pid.clone(), vec.clone()))
                            .collect();
                        let matched = match_face_to_person(
                            &face.embedding,
                            face_neighbours.get(i).map_or(&[][..], Vec::as_slice),
                            &pairs,
                            &photo_people,
                        );

                        let (person_id, assigned_by) = if let Some(pid) = matched {
                            let person_still_exists = tx
                                .query_row(
                                    "SELECT 1 FROM people WHERE id = ?1 LIMIT 1",
                                    [&pid],
                                    |row| row.get::<_, i64>(0),
                                )
                                .is_ok();
                            if person_still_exists {
                                // Side profiles and blurry faces join the person but do not
                                // move their average face, which would cause later misses.
                                let centroid = if quality >= MIN_SEED_FACE_QUALITY {
                                    local_centroids.iter_mut().find(|(id, _, _)| id == &pid)
                                } else {
                                    None
                                };
                                if let Some((_, count, vec)) = centroid {
                                    // Build on the stored average, not this batch's copy: a
                                    // merge or a removed face may have changed it meanwhile.
                                    let stored = tx
                                        .query_row(
                                            "SELECT face_count, centroid_blob FROM person_centroids
                                             WHERE person_id = ?1",
                                            [&pid],
                                            |row| {
                                                Ok((
                                                    row.get::<_, i64>(0)?,
                                                    row.get::<_, Vec<u8>>(1)?,
                                                ))
                                            },
                                        )
                                        .ok();
                                    if let Some((stored_count, blob)) = stored {
                                        if let Some(current) = decode_centroid_le(&blob) {
                                            *vec = current;
                                            *count = u64::try_from(stored_count).unwrap_or(*count);
                                        }
                                    }
                                    let updated =
                                        update_running_centroid(vec, *count, &face.embedding);
                                    *count += 1;
                                    *vec = updated.clone();
                                    let blob = encode_centroid_le(&updated);
                                    repo::ai::upsert_person_centroid(
                                        tx, &pid, *count, &blob, now_ms,
                                    )?;
                                }
                                photo_people.insert(pid.clone());
                                (Some(pid), "auto")
                            } else {
                                local_centroids.retain(|(id, _, _)| id != &pid);
                                (None, "unassigned")
                            }
                        } else {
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
                        repo::ai::set_face_quality(tx, &face_id, quality)?;
                        assigned_faces.push((fvid, face.embedding));
                    }
                }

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

                *outbox_tx.lock() = Some((
                    old_vision_ids,
                    assigned_vision,
                    assigned_faces,
                    local_centroids,
                ));
                Ok(())
            })
            .await?;

        // Commit in-memory centroid cache & on-disk vector indices ONLY after SQLite commits.
        let taken = outbox.lock().take();
        if let Some((old_vision_ids, assigned_vision, assigned_faces, updated_centroids)) = taken {
            if has_faces {
                *centroids.lock() = updated_centroids;
            }
            if !old_vision_ids.is_empty()
                || !assigned_vision.is_empty()
                || !assigned_faces.is_empty()
            {
                let vision_idx_clone = Arc::clone(&vision_idx);
                let faces_idx_clone = Arc::clone(&faces_idx);
                tokio::task::spawn_blocking(move || -> Result<(), AiError> {
                    for old_id in old_vision_ids {
                        let _ = vision_idx_clone.mark_deleted(old_id);
                    }
                    for (vid, vec) in assigned_vision {
                        vision_idx_clone.add(vid, &vec)?;
                    }
                    for (fvid, emb) in assigned_faces {
                        faces_idx_clone.add(fvid, &emb)?;
                    }
                    Ok(())
                })
                .await??;
            }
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

    if vision_idx.needs_compaction() {
        let idx = Arc::clone(&vision_idx);
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(err) = idx.compact_and_swap() {
                tracing::warn!(error = %err, "vision vector index compaction failed");
            }
        })
        .await;
    }
    if faces_idx.needs_compaction() {
        let idx = Arc::clone(&faces_idx);
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(err) = idx.compact_and_swap() {
                tracing::warn!(error = %err, "faces vector index compaction failed");
            }
        })
        .await;
    }

    Ok(processed)
}

/// Above this many faces to group, each face's neighbours come from the faces vector index
/// instead of comparing every pair of faces.
const CLUSTERING_PAIRWISE_MAX_FACES: usize = 3000;

/// Runs deterministic face matching against existing person centroids first, then Chinese Whispers
/// clustering over any remaining unassigned faces in `faces_index`.
///
/// Only unassigned faces added since the last run in this process are matched against known
/// people again (the first run after start, and the first after people changed, matches all of
/// them), and a run is skipped when the unassigned faces are the ones the last run left.
pub async fn run_face_clustering(state: &Arc<AppState>) -> Result<ClusterFacesResponse, AppError> {
    let generation = state.ai.people_generation();
    let mark = *state.ai.face_grouping_mark.lock();
    let matched_through = mark.map(|m| m.matched_through);
    let (unassigned, existing_centroids_raw, owners) = state
        .db
        .read(move |conn| {
            let unassigned = repo::ai::list_unassigned_faces_with_quality(conn)?;
            let any_new = unassigned
                .iter()
                .any(|&(_, vid, _, _)| matched_through.is_none_or(|m| vid > m));
            // People and their faces are only needed to match new faces.
            let (centroids, owners) = if any_new {
                (
                    repo::ai::list_person_centroids(conn)?,
                    repo::ai::list_assigned_face_owners(conn)?,
                )
            } else {
                (Vec::new(), Vec::new())
            };
            Ok((unassigned, centroids, owners))
        })
        .await?;

    if unassigned.is_empty() {
        return Ok(ClusterFacesResponse::default());
    }
    let input_fingerprint =
        super::coordinator::face_set_fingerprint(unassigned.iter().map(|&(_, vid, _, _)| vid));
    if mark.is_some_and(|m| m.leftover == input_fingerprint) {
        return Ok(ClusterFacesResponse::default());
    }
    let max_vid = input_fingerprint.2;

    let existing_centroids: Vec<(String, Vec<f32>)> = existing_centroids_raw
        .into_iter()
        .filter_map(|(pid, _cnt, blob)| {
            let vec = decode_centroid_le(&blob)?;
            if vec.is_empty() {
                None
            } else {
                Some((pid, vec))
            }
        })
        .collect();

    let faces_idx = Arc::clone(state.ai.faces_index());
    let (matched_existing, cluster_inputs, vid_to_face_id) =
        tokio::task::spawn_blocking(move || {
            let mut matched_existing: Vec<(String, String)> = Vec::new();
            let mut nodes = Vec::with_capacity(unassigned.len());
            // Each node's photo: two faces in one photo are never made the same new person.
            let mut node_photos: Vec<String> = Vec::with_capacity(unassigned.len());
            let mut vid_to_face_id = HashMap::with_capacity(unassigned.len());

            // Faces to vote with (unassigned ones compete as unknown), and who is already in
            // each photo.
            let mut voters: roaring::RoaringBitmap =
                unassigned.iter().map(|&(_, vid, _, _)| vid).collect();
            let mut owner_of: HashMap<u32, (String, Option<f32>)> =
                HashMap::with_capacity(owners.len());
            let mut people_in_photo: HashMap<String, HashSet<String>> = unassigned
                .iter()
                .map(|(_, _, _, asset_id)| (asset_id.clone(), HashSet::new()))
                .collect();
            for (vid, person_id, asset_id, quality) in owners {
                voters.insert(vid);
                if let Some(people) = people_in_photo.get_mut(&asset_id) {
                    people.insert(person_id.clone());
                }
                owner_of.insert(vid, (person_id, quality));
            }
            let vote_from = unassigned.len().saturating_sub(CLUSTERING_VOTE_MAX_FACES);
            let no_people = HashSet::new();

            for (pos, (face_id, vid, quality, asset_id)) in unassigned.into_iter().enumerate() {
                if let Some(vec) = faces_idx.flat().get_f32(vid) {
                    // Faces matched in an earlier run didn't match anyone then; only new ones
                    // are compared with known people again.
                    let is_new = matched_through.is_none_or(|m| vid > m);
                    if is_new {
                        let neighbours: Vec<NearFace> = if pos >= vote_from {
                            faces_idx
                                .search_hybrid(&vec, &voters, NEIGHBOUR_VOTE_K + 1)
                                .map(|(hits, _)| hits)
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|&(v, _)| v != vid)
                                .map(|(v, sim)| match owner_of.get(&v) {
                                    Some((p, quality)) => (Some(p.clone()), *quality, sim),
                                    None => (None, None, sim),
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let photo_people = people_in_photo.get(&asset_id).unwrap_or(&no_people);
                        if let Some(pid) = match_face_to_person(
                            &vec,
                            &neighbours,
                            &existing_centroids,
                            photo_people,
                        ) {
                            people_in_photo
                                .entry(asset_id)
                                .or_default()
                                .insert(pid.clone());
                            matched_existing.push((face_id, pid));
                            continue;
                        }
                    }
                    // Side profiles, tiny or blurry faces may join an existing person above but
                    // never start a new one (faces from before quality scoring are allowed).
                    if quality.is_some_and(|q| q < MIN_SEED_FACE_QUALITY) {
                        continue;
                    }
                    nodes.push((vid, vec));
                    node_photos.push(asset_id);
                    vid_to_face_id.insert(vid, face_id);
                }
            }

            let clusters = if nodes.len() > CLUSTERING_PAIRWISE_MAX_FACES {
                chinese_whispers_cluster_indexed_in_photos(
                    &nodes,
                    Some(&node_photos),
                    &faces_idx,
                    DEFAULT_CW_SIM_THRESHOLD,
                    MIN_NEW_PERSON_FACES,
                    CW_SEED,
                )
            } else if nodes.len() >= 2 {
                chinese_whispers_cluster_in_photos(
                    &nodes,
                    Some(&node_photos),
                    DEFAULT_CW_SIM_THRESHOLD,
                    MIN_NEW_PERSON_FACES,
                    CW_SEED,
                )
            } else {
                Vec::new()
            };
            (matched_existing, clusters, vid_to_face_id)
        })
        .await
        .map_err(|e| AppError::internal(format!("Face clustering worker panicked: {e}")))?;

    let mut prepared_clusters: Vec<(Vec<String>, Vec<u8>)> =
        Vec::with_capacity(cluster_inputs.len());
    let mut faces_assigned = matched_existing.len() as u64;

    for cluster_vids in cluster_inputs {
        let mut face_ids = Vec::with_capacity(cluster_vids.len());
        let mut sum: Vec<f32> = Vec::new();
        for vid in cluster_vids {
            let vec = state.ai.faces_index().flat().get_f32(vid);
            if let (Some(fid), Some(vec)) = (vid_to_face_id.get(&vid), vec) {
                if sum.is_empty() {
                    sum = vec![0.0; vec.len()];
                }
                for (acc, &v) in sum.iter_mut().zip(vec.iter()) {
                    *acc += v;
                }
                face_ids.push(fid.clone());
            }
        }
        if face_ids.len() < 2 || sum.is_empty() {
            continue;
        }
        faces_assigned += face_ids.len() as u64;
        let centroid = l2_normalize(&sum);
        let blob = encode_centroid_le(&centroid);
        prepared_clusters.push((face_ids, blob));
    }

    if matched_existing.is_empty() && prepared_clusters.is_empty() {
        // Nothing matched or grouped: the same unassigned faces would find nothing next time.
        let next_mark = super::coordinator::FaceGroupingMark {
            matched_through: max_vid,
            leftover: input_fingerprint,
        };
        state.ai.set_face_grouping_mark(generation, Some(next_mark));
        return Ok(ClusterFacesResponse::default());
    }

    let clusters_created = prepared_clusters.len() as u64;
    let now_ms = Utc::now().timestamp_millis();
    let faces_idx_recompute = Arc::clone(state.ai.faces_index());

    state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut touched_people: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (face_id, person_id) in &matched_existing {
                tx.execute(
                    "UPDATE faces SET person_id = ?1 WHERE id = ?2 AND person_id IS NULL",
                    truongphoto_db::rusqlite::params![person_id, face_id],
                )?;
                touched_people.insert(person_id.clone());
            }
            for pid in touched_people {
                let _ = crate::routes::people::recompute_person_centroid(
                    &tx,
                    &faces_idx_recompute,
                    &pid,
                    now_ms,
                );
            }
            for (face_ids, blob) in &prepared_clusters {
                repo::people::create_person_for_cluster(&tx, face_ids, blob, now_ms)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    // People changed (new groups, faces added to people): faces this run left may now match
    // them, so the next run compares every unassigned face again.
    state.ai.people_changed();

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

/// Spawns the cancellable Stage 2 AI background worker and 60s idle ORT session eviction sweep.
pub fn spawn_ai_background_tasks(state: Arc<AppState>) -> Vec<JoinHandle<()>> {
    let worker_state = Arc::clone(&state);
    let worker_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(STAGE2_FALLBACK_POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut throttle_rx = worker_state.throttle_rx.clone();

        loop {
            tokio::select! {
                _ = worker_state.shutdown_token.cancelled() => break,
                _ = worker_state.ai.wake.notified() => {}
                _ = interval.tick() => {}
                res = throttle_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    if throttle_rx.borrow_and_update().active {
                        continue;
                    }
                }
            }

            if worker_state.shutdown_token.is_cancelled() {
                break;
            }

            let mut processed_since_cluster = 0usize;
            let mut last_clustering = std::time::Instant::now();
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
                match process_stage2_batch(&worker_state, batch_size).await {
                    Ok(0) => break,
                    Ok(n) => {
                        ANALYSING.store(true, std::sync::atomic::Ordering::Relaxed);
                        processed_since_cluster += n;
                        // Group faces now and then while analysing (each run compares all
                        // unassigned faces, so not after every few photos); always at the end.
                        if processed_since_cluster >= CLUSTERING_EVERY_PHOTOS
                            || last_clustering.elapsed() >= CLUSTERING_EVERY
                        {
                            let _guard = worker_state.ai.worker_lock.lock().await;
                            let _ = run_face_clustering(&worker_state).await;
                            drop(_guard);
                            processed_since_cluster = 0;
                            last_clustering = std::time::Instant::now();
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
                        tracing::warn!(error = %err, "stage2 AI background batch failed");
                        break;
                    }
                }
            }
            ANALYSING.store(false, std::sync::atomic::Ordering::Relaxed);
            if processed_since_cluster > 0 && !worker_state.shutdown_token.is_cancelled() {
                let _guard = worker_state.ai.worker_lock.lock().await;
                let _ = run_face_clustering(&worker_state).await;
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
                    // While a full-screen game or video runs, AI is paused: give its GPU memory
                    // back after a short grace period instead of the usual idle wait.
                    let fullscreen = {
                        let throttle = evict_state.throttle_rx.borrow();
                        throttle.active && throttle.reason.as_deref() == Some("fullscreen")
                    };
                    let idle_unload_secs = if fullscreen {
                        match idle_unload_secs {
                            0 => FULLSCREEN_UNLOAD_SECS,
                            secs => secs.min(FULLSCREEN_UNLOAD_SECS),
                        }
                    } else {
                        idle_unload_secs
                    };
                    if idle_unload_secs > 0 {
                        let max_idle = Duration::from_secs(idle_unload_secs);
                        let evicted = evict_state
                            .ai
                            .pipeline()
                            .ort
                            .evict_idle_sessions(max_idle);
                        let chat_evicted = evict_state
                            .ai
                            .pipeline()
                            .chat
                            .evict_idle(max_idle);
                        if evicted > 0 || chat_evicted > 0 {
                            tracing::debug!(
                                evicted,
                                chat_evicted,
                                idle_unload_secs,
                                "evicted idle AI sessions"
                            );
                        }
                    }
                }
            }
        }
    });

    vec![worker_task, startup_merge_task, eviction_task]
}
