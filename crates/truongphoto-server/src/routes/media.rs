use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::ingest::cache_mgr::{safe_join_no_symlinks, safe_join_relative};
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{
        header::{
            ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
            CONTENT_TYPE, ETAG, IF_NONE_MATCH, RANGE,
        },
        HeaderMap, HeaderName, HeaderValue, StatusCode,
    },
    response::Response,
};
use chrono::Utc;
use serde::Deserialize;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use truongphoto_core::{
    AssetFileView, AssetKind, AssetSummary, CacheEntryKind, FileRole, FolderRecord, LruCacheEntry,
    RbacScope,
};
use truongphoto_db::repo;
use truongphoto_media::{
    classify::{classify_extension, is_raw_extension, MediaCategory},
    decode::{full_size_jpeg, generate_preview_webp, generate_thumb_and_histogram},
    metadata::{extract_livp_entry_bytes, inspect_livp},
    raw::demosaic_raw_to_jpeg,
    video::{transcode_live_clip_to_mp4, transcode_to_hls, video_capabilities},
};

/// Live Photo clips (a few seconds each) convert under their own limit, so a long video's HLS
/// conversion, which can run for minutes even after its player gave up, never holds them up.
static LIVE_CLIP_CONVERSIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn live_clip_permit() -> Option<tokio::sync::SemaphorePermit<'static>> {
    LIVE_CLIP_CONVERSIONS.acquire().await.ok()
}

/// Keep both waits in the caller. A cancelled viewer drops queued work immediately.
/// Once a blocking decode starts it cannot be cancelled, so the task must own
/// the slot and the per-file lock until its output has been recorded as well.
async fn finish_cache_write<P, T>(
    guard: tokio::sync::OwnedMutexGuard<()>,
    permit: impl std::future::Future<Output = Option<P>> + Send,
    work: impl std::future::Future<Output = Result<T, AppError>> + Send + 'static,
) -> Result<T, AppError>
where
    P: Send + 'static,
    T: Send + 'static,
{
    let slot = permit
        .await
        .ok_or_else(|| AppError::internal("Media workers stopped."))?;
    tokio::spawn(async move {
        let _held = (guard, slot);
        work.await
    })
    .await
    .map_err(|err| AppError::internal(format!("Media cache task stopped: {err}")))?
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct OriginalQuery {
    pub retry: u32,
    pub file_role: Option<String>,
    pub mode: Option<String>,
    pub download: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct LiveVideoQuery {
    pub raw: Option<String>,
}

pub(crate) fn asset_prefix(asset_id: &str) -> &str {
    let len = asset_id.len().min(2);
    &asset_id[..len]
}

fn asset_prefix_two(asset_id: &str) -> (&str, &str) {
    if asset_id.len() >= 4 {
        (&asset_id[0..2], &asset_id[2..4])
    } else if asset_id.len() >= 2 {
        (&asset_id[0..2], "00")
    } else {
        ("00", "00")
    }
}

pub(crate) fn resolve_asset_file_path(
    folder: &FolderRecord,
    file: &AssetFileView,
) -> Result<PathBuf, AppError> {
    resolve_original(
        &folder.root_path,
        &file.rel_path,
        folder.is_offline || file.is_missing,
    )
}

pub(crate) fn resolve_original(
    root: &str,
    relative: &str,
    unavailable: bool,
) -> Result<PathBuf, AppError> {
    if unavailable {
        return Err(AppError::not_found(
            "Media file is currently offline or missing.",
        ));
    }
    let full = safe_join_no_symlinks(Path::new(root), relative)
        .ok_or_else(|| AppError::not_found("Invalid media file path."))?;
    if !full.is_file() {
        return Err(AppError::not_found("Media file does not exist on disk."));
    }
    Ok(full)
}

/// [`resolve_asset_file_path`] off the request threads: a sleeping external drive or a slow
/// network share can take seconds to answer, which would hold up every other request.
pub(crate) async fn resolve_asset_file_path_async(
    folder: &FolderRecord,
    file: &AssetFileView,
) -> Result<PathBuf, AppError> {
    let (folder, file) = (folder.clone(), file.clone());
    tokio::task::spawn_blocking(move || resolve_asset_file_path(&folder, &file))
        .await
        .map_err(|e| AppError::internal(format!("File lookup failed: {e}")))?
}

fn build_content_disposition_attachment(raw_rel_path: &str) -> String {
    let base = Path::new(raw_rel_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download.bin");
    let clean_utf8: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '"'))
        .collect();
    let utf8_name = if clean_utf8.trim().is_empty() {
        "download.bin".to_string()
    } else {
        clean_utf8
    };
    let ascii_fallback: String = utf8_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = if ascii_fallback.trim().is_empty() {
        "download.bin".to_string()
    } else {
        ascii_fallback
    };
    // RFC 5987 percent-encoding for UTF-8 filename*
    let mut encoded = String::with_capacity(utf8_name.len() * 2);
    for &b in utf8_name.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            encoded.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn sanitize_download_filename(rel_path: &str) -> String {
    let raw = Path::new(rel_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download.bin");
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '"'))
        .collect();
    if cleaned.trim().is_empty() {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

fn atomic_write_bytes_sync(dest: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    truongphoto_core::process::atomic_write_bytes(dest, bytes)
}

fn check_etag_match(req_headers: &HeaderMap, etag: &str) -> bool {
    let Some(val) = req_headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    val.split(',').any(|tag| {
        let trimmed = tag.trim();
        let unweak = trimmed.strip_prefix("W/").unwrap_or(trimmed);
        unweak == etag || trimmed == "*"
    })
}

pub(crate) struct ServeSliceOptions<'a> {
    pub path: &'a Path,
    pub slice_offset: u64,
    pub slice_len: u64,
    pub content_type: &'a str,
    pub etag: &'a str,
    pub cache_control: Option<&'a str>,
    pub download_filename: Option<&'a str>,
    pub extra_header: Option<(&'a str, &'a str)>,
}

pub(crate) async fn serve_file_slice_with_range(
    opts: ServeSliceOptions<'_>,
    req_headers: &HeaderMap,
) -> Result<Response, AppError> {
    let ServeSliceOptions {
        path,
        slice_offset,
        slice_len,
        content_type,
        etag,
        cache_control,
        download_filename,
        extra_header,
    } = opts;
    if check_etag_match(req_headers, etag) && !req_headers.contains_key(RANGE) {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag);
        if let Some(cc) = cache_control {
            builder = builder.header(CACHE_CONTROL, cc);
        }
        return builder
            .body(Body::empty())
            .map_err(|e| AppError::internal(format!("Failed to build 304 response: {e}")));
    }

    // RFC 9110 §13.1.5: validate `If-Range` against strong ETag so iOS Safari / AppleCoreMedia
    // receives `200 OK` full content instead of corrupt `206` chunks if the media file changed.
    let if_range_allows_partial = match req_headers
        .get(axum::http::header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
    {
        Some(raw) => {
            let trimmed = raw.trim();
            !trimmed.starts_with("W/") && trimmed == etag
        }
        None => true,
    };

    let range_header = if if_range_allows_partial {
        req_headers.get(RANGE).and_then(|v| v.to_str().ok())
    } else {
        None
    };

    let (status, start, end, content_range_val) = if let Some(raw_range) = range_header {
        if slice_len == 0 {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(CONTENT_RANGE, "bytes */0")
                .body(Body::empty())
                .map_err(|e| AppError::internal(format!("Failed to build 416 response: {e}")));
        }

        let validated = http_range_header::parse_range_header(raw_range)
            .and_then(|parsed| parsed.validate(slice_len));

        let ranges = match validated {
            Ok(r) if !r.is_empty() => r,
            _ => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(CONTENT_RANGE, format!("bytes */{slice_len}"))
                    .body(Body::empty())
                    .map_err(|e| AppError::internal(format!("Failed to build 416 response: {e}")));
            }
        };

        let first = &ranges[0];
        let s = *first.start();
        let e = *first.end();
        (
            StatusCode::PARTIAL_CONTENT,
            s,
            e,
            Some(format!("bytes {s}-{e}/{slice_len}")),
        )
    } else if slice_len == 0 {
        let mut resp = Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, content_type)
            .header(ACCEPT_RANGES, "bytes")
            .header(CONTENT_LENGTH, "0")
            .header(ETAG, etag)
            .body(Body::empty())
            .map_err(|e| AppError::internal(format!("Failed to build empty response: {e}")))?;
        if let Some(cc) = cache_control {
            if let Ok(v) = HeaderValue::from_str(cc) {
                resp.headers_mut().insert(CACHE_CONTROL, v);
            }
        }
        return Ok(resp);
    } else {
        (StatusCode::OK, 0, slice_len - 1, None)
    };

    let chunk_len = end - start + 1;
    let mut file = tokio::fs::File::open(path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::not_found("Media file not found.")
        } else {
            AppError::internal(format!("Failed to open media file: {e}"))
        }
    })?;

    file.seek(SeekFrom::Start(slice_offset.saturating_add(start)))
        .await
        .map_err(|e| AppError::internal(format!("Failed to seek media file: {e}")))?;

    let limited = file.take(chunk_len);
    // 256 KB reads: the default 4 KB means a syscall and a body chunk per 4 KB of video.
    let stream = ReaderStream::with_capacity(limited, 256 * 1024);

    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, chunk_len.to_string())
        .header(ETAG, etag);

    if let Some(cr) = content_range_val {
        builder = builder.header(CONTENT_RANGE, cr);
    }
    if let Some(cc) = cache_control {
        builder = builder.header(CACHE_CONTROL, cc);
    }
    if let Some(fname) = download_filename {
        builder = builder.header(
            CONTENT_DISPOSITION,
            build_content_disposition_attachment(fname),
        );
    }
    if let Some((hk, hv)) = extra_header {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(hk.as_bytes()),
            HeaderValue::from_str(hv),
        ) {
            builder = builder.header(name, val);
        }
    }

    builder
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::internal(format!("Failed to build media response: {e}")))
}

/// Query string for `GET /api/media/{id}/thumb`.
#[derive(Debug, Deserialize, Default)]
pub struct ThumbQuery {
    /// Thumbnail version from the layout or asset summary for long-lived browser caching.
    #[serde(default)]
    pub v: Option<String>,
}

/// Generates and records the 400 px thumbnail for an asset whose thumbnail file is missing.
///
/// Shared by on-demand `GET /api/media/{id}/thumb` requests and the background thumbnail backfill.
/// Failures are remembered for a while so unreadable files are not re-decoded on every request.
pub(crate) async fn generate_missing_thumb(
    state: &Arc<AppState>,
    guard: tokio::sync::OwnedMutexGuard<()>,
    asset_id: &str,
    summary: &AssetSummary,
    files: &[AssetFileView],
    folder: &FolderRecord,
    thumbs_dir: &Path,
) -> Result<(PathBuf, i64), AppError> {
    if state.cache_mgr.thumb_failed_recently(asset_id) {
        return Err(AppError::not_found(
            "Thumbnail is not available for this item.",
        ));
    }
    if summary.kind == AssetKind::Video && video_capabilities().ffmpeg_path.is_none() {
        state.cache_mgr.record_thumb_failure(asset_id);
        return Err(AppError::not_found(
            "Video thumbnails need ffmpeg, which was not found on this computer.",
        ));
    }

    let src_file = summary
        .kind
        .display_file(files)
        .ok_or_else(|| AppError::not_found("No physical media file available."))?;
    let src_path = resolve_asset_file_path_async(folder, src_file).await?;

    let (p0, p1) = asset_prefix_two(asset_id);
    // A superseded request can safely discard its own output without
    // touching an adopted thumbnail from the scanner or another request.
    let rel_path = format!(
        "{p0}/{p1}/{asset_id}-{}.webp",
        uuid::Uuid::new_v4().simple()
    );
    let dest_path = thumbs_dir.join(&rel_path);
    let dest_clone = dest_path.clone();

    let src_file = src_file.clone();
    let previous_thumb = summary.thumb_rel_path.clone();
    let asset_id = asset_id.to_owned();
    let permit = state.cache_mgr.acquire_image_decode_permit();
    let state = Arc::clone(state);
    finish_cache_write(guard, permit, async move {
        let _activity = state.resources.activity.thumbs.start();
        let generated = tokio::task::spawn_blocking(move || {
            generate_thumb_and_histogram(&src_path, &dest_clone)
        })
        .await
        .map_err(|e| AppError::internal(format!("Thumbnail worker panicked: {e}")))?;
        let generated = match generated {
            Ok(g) => g,
            Err(e) => {
                state.cache_mgr.record_thumb_failure(&asset_id);
                return Err(AppError::internal(format!(
                    "Failed to generate thumbnail: {e}"
                )));
            }
        };

        let version = repo::assets::thumb_version(&rel_path);
        let stats = repo::assets::ThumbStatsRow {
            avg_rgb: generated.avg_rgb,
            thumbhash: generated.thumbhash,
            sharpness: generated.sharpness,
        };
        let result = state
            .db
            .write_thumbnails(move |conn| {
                repo::assets::record_generated_thumb(
                    conn,
                    &src_file,
                    previous_thumb.as_deref(),
                    &rel_path,
                    &stats,
                    generated.dhash64,
                )
            })
            .await;
        if matches!(result, Err(truongphoto_db::DbError::NotFound(_))) {
            let _ = tokio::fs::remove_file(&dest_path).await;
            return Err(AppError::not_found(
                "Photo changed during thumbnail generation.",
            ));
        }
        result?;

        Ok((dest_path, version))
    })
    .await
}

/// `GET /api/media/{id}/thumb` (Authenticated + RbacContext).
pub async fn get_thumb(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    Query(thumb_query): Query<ThumbQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let include_trashed = rbac.auth.user.role.can_contribute();
    thumb_response(
        state,
        rbac.scope,
        include_trashed,
        asset_id,
        thumb_query.v.and_then(|s| s.parse().ok()),
        req_headers,
    )
    .await
}

async fn existing_thumbnail(
    dir: &Path,
    relative: Option<&str>,
) -> Option<(PathBuf, std::fs::Metadata, i64)> {
    let relative = relative?;
    let path = safe_join_relative(dir, relative)?;
    let metadata = tokio::fs::metadata(&path).await.ok()?;
    metadata
        .is_file()
        .then(|| (path, metadata, repo::assets::thumb_version(relative)))
}

/// Serves (generating if needed) the 400 px thumbnail of `asset_id` visible within `scope`.
pub(crate) async fn thumb_response(
    state: Arc<AppState>,
    scope: RbacScope,
    include_trashed: bool,
    asset_id: String,
    requested_version: Option<i64>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let scope_refresh = scope.clone();
    let aid_lookup = asset_id.clone();
    let location = state
        .db
        .read(move |conn| {
            repo::assets::thumbnail_location(conn, &scope, &aid_lookup, include_trashed)
        })
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;
    let thumbs_dir = location
        .directory
        .map(PathBuf::from)
        .unwrap_or_else(|| state.default_paths.thumbnails_dir.clone());
    let (thumb_path, meta, version) = if let Some(existing) =
        existing_thumbnail(&thumbs_dir, location.rel_path.as_deref()).await
    {
        existing
    } else {
        let guard = state
            .cache_mgr
            .singleflight_lock(&format!("thumb:{asset_id}"))
            .await;
        let aid2 = asset_id.clone();
        let default_paths = state.default_paths.clone();
        let (refreshed, settings) = state
            .db
            .read(move |conn| {
                let asset = repo::assets::get_asset_with_files_filtered(
                    conn,
                    &scope_refresh,
                    &aid2,
                    include_trashed,
                )?;
                Ok((
                    asset,
                    repo::settings::load_app_settings(conn, &default_paths)?,
                ))
            })
            .await?;
        let (summary, files, folder, _) =
            refreshed.ok_or_else(|| AppError::not_found("Asset not found."))?;
        let dir = Path::new(&settings.thumbnails_dir);
        // Recheck the source and the active storage directory after waiting.
        match existing_thumbnail(dir, summary.thumb_rel_path.as_deref()).await {
            Some(ready) => ready,
            None => {
                let (path, version) = generate_missing_thumb(
                    &state, guard, &asset_id, &summary, &files, &folder, dir,
                )
                .await?;
                let meta = tokio::fs::metadata(&path)
                    .await
                    .map_err(|e| AppError::internal(format!("Failed to stat thumb: {e}")))?;
                (path, meta, version)
            }
        }
    };
    // A stale layout may request the version that preceded an edit. Do not
    // pin today's pixels to yesterday's URL in the browser cache.
    let thumb_cache_control = if requested_version == Some(version) {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let etag = format!("\"{asset_id}-thumb-{version}-{}-{mtime_ms}\"", meta.len());
    serve_file_slice_with_range(
        ServeSliceOptions {
            path: &thumb_path,
            slice_offset: 0,
            slice_len: meta.len(),
            content_type: "image/webp",
            etag: &etag,
            cache_control: Some(thumb_cache_control),
            download_filename: None,
            extra_header: None,
        },
        &req_headers,
    )
    .await
}

/// `GET /api/media/{id}/preview` (Authenticated + RbacContext; 2048px singleflight LRU cached WebP).
pub async fn get_preview(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    Query(query): Query<PreviewQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let include_trashed = rbac.auth.user.role.can_contribute();
    let edge = if query.size == Some(PHONE_PREVIEW_EDGE) {
        PHONE_PREVIEW_EDGE
    } else {
        PREVIEW_EDGE
    };
    preview_response(
        state,
        rbac.scope,
        include_trashed,
        asset_id,
        edge,
        query.retry > 0,
        req_headers,
    )
    .await
}

/// Long edge of viewer previews.
pub(crate) const PREVIEW_EDGE: u32 = 2048;
/// Smaller previews requested by phones (`?size=1280`): same sharpness on a phone screen,
/// about half the bytes over Wi-Fi.
pub(crate) const PHONE_PREVIEW_EDGE: u32 = 1280;

/// Query string for `GET /api/media/{id}/preview`.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct PreviewQuery {
    pub retry: u32,
    pub size: Option<u32>,
}

struct MediaSource {
    asset: repo::assets::AssetWithFiles,
    settings: truongphoto_core::AppSettings,
    revision: i64,
}

/// Keep file IDs, source metadata and cache generation from one read.
/// Decoding and streaming happen after this short transaction ends.
async fn media_source(
    state: &AppState,
    scope: RbacScope,
    asset_id: &str,
    include_trashed: bool,
) -> Result<MediaSource, AppError> {
    let id = asset_id.to_owned();
    let default_paths = state.default_paths.clone();
    state
        .db
        .read(move |conn| {
            let snapshot = conn.unchecked_transaction()?;
            let Some(asset) = repo::assets::get_asset_with_files_filtered(
                &snapshot,
                &scope,
                &id,
                include_trashed,
            )?
            else {
                return Ok(None);
            };
            let settings = repo::settings::load_app_settings(&snapshot, &default_paths)?;
            let revision = repo::ingest::media_revision(&snapshot, &id)?;
            snapshot.commit()?;
            Ok(Some(MediaSource {
                asset,
                settings,
                revision,
            }))
        })
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))
}

// A conversion started before an edit can finish after it. Isolate its
// output, failure backoff and waiters from the current file. Revision zero
// keeps existing cache paths after an upgrade.
fn cache_stem(asset_id: &str, revision: i64) -> String {
    if revision == 0 {
        asset_id.to_owned()
    } else {
        format!("{asset_id}-r{revision}")
    }
}
pub(crate) fn preview_name(asset_id: &str, revision: i64) -> String {
    format!("{}.webp", cache_stem(asset_id, revision))
}

async fn cached_file(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file())
}

fn modified_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// Path of the cached preview of `asset_id` with long edge `edge`, generating it if needed.
pub(crate) async fn ensure_preview(
    state: &Arc<AppState>,
    scope: RbacScope,
    include_trashed: bool,
    asset_id: &str,
    edge: u32,
    retry: bool,
) -> Result<(PathBuf, i64), AppError> {
    let MediaSource {
        asset: (summary, files, folder, _),
        settings,
        revision,
    } = media_source(state, scope, asset_id, include_trashed).await?;
    let asset_id = asset_id.to_string();
    let cache_dir = PathBuf::from(&settings.cache_dir);
    let p0 = asset_prefix(&asset_id);
    // Never write the RAW fallback to the companion's preview. The
    // JPEG can return unchanged and still use the same media revision.
    let fallback = summary.kind.temporary_raw(&files);
    let file_name = if fallback.is_some() {
        format!("{}-temporary-raw.webp", cache_stem(&asset_id, revision))
    } else {
        preview_name(&asset_id, revision)
    };
    let rel_path = if edge == PREVIEW_EDGE {
        format!("previews/{p0}/{file_name}")
    } else {
        format!("previews_{edge}/{p0}/{file_name}")
    };
    let dest_path = cache_dir.join(&rel_path);
    let cache_key = if fallback.is_some() {
        format!("preview_{edge}:{asset_id}:r{revision}:temporary-raw")
    } else if revision == 0 {
        format!("preview_{edge}:{asset_id}")
    } else {
        format!("preview_{edge}:{asset_id}:r{revision}")
    };

    if cached_file(&dest_path).await {
        state.cache_mgr.touch_throttled(&cache_key).await;
        return Ok((dest_path, revision));
    }
    // A file that couldn't be turned into a preview isn't decoded again on every open.
    let failure_key = cache_key.clone();
    if !retry && state.cache_mgr.thumb_failed_recently(&failure_key) {
        return Err(AppError::not_found(
            "A preview of this photo couldn't be made. Try again in a few minutes.",
        ));
    }
    // A smaller (phone) preview is cut from the full viewer preview when that is already
    // cached on the app drive: ~50 ms instead of decoding the original from a slow disk.
    let full_preview = cache_dir.join("previews").join(p0).join(&file_name);
    let src_file = fallback
        .or_else(|| summary.kind.display_file(&files))
        .ok_or_else(|| AppError::not_found("No physical media file available."))?;
    let original = resolve_asset_file_path_async(&folder, src_file).await?;

    let guard = state.cache_mgr.singleflight_lock(&cache_key).await;
    if cached_file(&dest_path).await {
        state.cache_mgr.touch_throttled(&cache_key).await;
        return Ok((dest_path, revision));
    }
    // The first request may have failed while others were waiting.
    if state.cache_mgr.decode_blocked(&failure_key, retry) {
        return Err(AppError::not_found(
            "A preview of this photo couldn't be made. Try again in a few minutes.",
        ));
    }
    let st = Arc::clone(state);
    let out = dest_path.clone();
    finish_cache_write(
        guard,
        state.cache_mgr.acquire_image_decode_permit(),
        async move {
            let from_cache =
                (edge < PREVIEW_EDGE && cached_file(&full_preview).await).then_some(full_preview);
            let _activity = st.resources.activity.thumbs.start();
            let size_bytes = match tokio::task::spawn_blocking(move || {
                // If the cached preview was evicted in the meantime, use the original.
                match from_cache {
                    Some(cached) => generate_preview_webp(&cached, &out, edge)
                        .or_else(|_| generate_preview_webp(&original, &out, edge)),
                    None => generate_preview_webp(&original, &out, edge),
                }
            })
            .await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    st.cache_mgr.record_decode_failure(&failure_key, retry);
                    return Err(AppError::internal(format!(
                        "Failed to generate preview: {e}"
                    )));
                }
                Err(e) => return Err(AppError::internal(format!("Preview worker panicked: {e}"))),
            };

            let now_ms = Utc::now().timestamp_millis();
            st.cache_mgr
                .record_and_evict(
                    LruCacheEntry {
                        cache_key,
                        asset_id: Some(asset_id),
                        kind: CacheEntryKind::Preview2048,
                        rel_path,
                        size_bytes,
                        last_accessed_ms: now_ms,
                        created_at_ms: now_ms,
                    },
                    &cache_dir,
                    settings.cache_limit_gb,
                )
                .await
                .map_err(|e| AppError::internal(format!("Failed to record cache entry: {e}")))?;
            Ok::<(), AppError>(())
        },
    )
    .await?;

    Ok((dest_path, revision))
}

/// Serves (generating if needed) the preview of `asset_id` visible within `scope`.
pub(crate) async fn preview_response(
    state: Arc<AppState>,
    scope: RbacScope,
    include_trashed: bool,
    asset_id: String,
    edge: u32,
    retry: bool,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let (dest_path, revision) =
        ensure_preview(&state, scope, include_trashed, &asset_id, edge, retry).await?;
    let meta = tokio::fs::metadata(&dest_path)
        .await
        .map_err(|e| AppError::internal(format!("Failed to stat preview: {e}")))?;
    let etag = format!(
        "\"{asset_id}-preview-{edge}-r{revision}-{}-{}\"",
        meta.len(),
        modified_ns(&meta)
    );
    serve_file_slice_with_range(
        ServeSliceOptions {
            path: &dest_path,
            slice_offset: 0,
            slice_len: meta.len(),
            content_type: "image/webp",
            etag: &etag,
            cache_control: Some("private, no-cache"),
            download_filename: None,
            extra_header: None,
        },
        &req_headers,
    )
    .await
}

/// `GET /api/media/{id}/original` (Authenticated + RbacContext; Range + ?file_role + ?mode=raw_demosaic + ?download=1).
pub async fn get_original(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    Query(query): Query<OriginalQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let include_trashed = rbac.auth.user.role.can_contribute();
    original_response(
        state,
        rbac.scope,
        include_trashed,
        asset_id,
        query,
        req_headers,
    )
    .await
}

/// Serves the original file (or a RAW demosaic) of `asset_id` visible within `scope`.
pub(crate) async fn original_response(
    state: Arc<AppState>,
    scope: RbacScope,
    include_trashed: bool,
    asset_id: String,
    query: OriginalQuery,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let MediaSource {
        asset: (_, files, folder, _),
        settings,
        revision,
    } = media_source(&state, scope, &asset_id, include_trashed).await?;
    let stem = cache_stem(&asset_id, revision);

    let want_download = matches!(
        query.download.as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    );

    if query.mode.as_deref() == Some("raw_demosaic") {
        let retry = query.retry > 0;
        // Zoom keeps the selected JPEG/HEIC companion. Only an explicit
        // RAW selection should switch from the still to its camera negative.
        let companion = query.file_role.as_deref() == Some(FileRole::JpegCompanion.as_str());
        let raw_file = if companion {
            files
                .iter()
                .find(|f| f.file_role == FileRole::JpegCompanion && !f.is_missing)
                .ok_or_else(|| AppError::not_found("Paired still unavailable."))?
        } else {
            files
                .iter()
                .find(|f| f.file_role == FileRole::Raw && !f.is_missing)
                .or_else(|| {
                    files
                        .iter()
                        .find(|f| is_raw_extension(&f.extension) && !f.is_missing)
                })
                .or_else(|| {
                    files.iter().find(|f| {
                        f.file_role == FileRole::Primary
                            && !f.is_missing
                            && matches!(
                                classify_extension(&f.extension),
                                Some(MediaCategory::Photo | MediaCategory::Livp)
                            )
                    })
                })
                .ok_or_else(|| AppError::not_found("No RAW file available for asset."))?
        };
        let is_raw = raw_file.file_role == FileRole::Raw || is_raw_extension(&raw_file.extension);
        // Eviction removes the whole entry directory. A full-size HEIC
        // and a RAW conversion may both be open on the same photo.
        let stem = if companion {
            format!("{stem}-companion")
        } else {
            stem
        };
        let src_path = resolve_asset_file_path_async(&folder, raw_file).await?;
        let cache_dir = PathBuf::from(&settings.cache_dir);
        let p0 = asset_prefix(&asset_id);
        let rel_dir = format!("raw/{p0}/{stem}");
        let entry_dir = cache_dir.join(&rel_dir);
        // RAW and full-size (HEIC, TIFF, ...) conversions keep separate files and cache keys, so a
        // RAW that joins the photo later isn't served the earlier non-RAW conversion.
        let (jpeg_name, decoder_name_file, cache_key) = if is_raw {
            ("demosaic.jpg", "decoder.txt", format!("raw_full:{stem}"))
        } else {
            ("full.jpg", "full-decoder.txt", format!("full_jpeg:{stem}"))
        };
        let jpeg_path = entry_dir.join(jpeg_name);
        let decoder_path = entry_dir.join(decoder_name_file);

        let decoder_name = if cached_file(&jpeg_path).await {
            state.cache_mgr.touch_throttled(&cache_key).await;
            tokio::fs::read_to_string(&decoder_path)
                .await
                .unwrap_or_else(|_| "embedded_preview".to_string())
        } else {
            let guard = state.cache_mgr.singleflight_lock(&cache_key).await;
            if cached_file(&jpeg_path).await {
                state.cache_mgr.touch_throttled(&cache_key).await;
                tokio::fs::read_to_string(&decoder_path)
                    .await
                    .unwrap_or_else(|_| "embedded_preview".to_string())
            } else if state.cache_mgr.decode_blocked(&cache_key, retry) {
                // A photo that couldn't be converted isn't decoded again on every zoom.
                return Err(AppError::not_found(
                    "This photo couldn't be shown at full size. Try again in a few minutes.",
                ));
            } else {
                let jpeg_clone = jpeg_path.clone();
                let dec_clone = decoder_path;
                let permit = state.cache_mgr.acquire_raw_demosaic_permit();
                let state = Arc::clone(&state);
                finish_cache_write(guard, permit, async move {
                    let (bytes_len, decoder_str) = tokio::task::spawn_blocking(move || {
                        let (jpeg_bytes, backend) = if is_raw {
                            demosaic_raw_to_jpeg(&src_path)?
                        } else {
                            (full_size_jpeg(&src_path)?, "full_decode")
                        };
                        // Write metadata sidecar BEFORE the primary artifact so any concurrent reader
                        // observing `demosaic.jpg` always finds the matching `decoder.txt`.
                        atomic_write_bytes_sync(&dec_clone, backend.as_bytes())?;
                        atomic_write_bytes_sync(&jpeg_clone, &jpeg_bytes)?;
                        Ok::<_, truongphoto_media::MediaError>((
                            (jpeg_bytes.len() + backend.len()) as u64,
                            backend.to_string(),
                        ))
                    })
                    .await
                    .map_err(|e| AppError::internal(format!("RAW demosaic worker panicked: {e}")))?
                    .map_err(|e| {
                        state.cache_mgr.record_decode_failure(&cache_key, retry);
                        AppError::internal(format!("RAW demosaic failed: {e}"))
                    })?;

                    let now_ms = Utc::now().timestamp_millis();
                    state
                        .cache_mgr
                        .record_and_evict(
                            LruCacheEntry {
                                cache_key,
                                asset_id: Some(asset_id.clone()),
                                kind: CacheEntryKind::RawFull,
                                rel_path: rel_dir,
                                size_bytes: bytes_len,
                                last_accessed_ms: now_ms,
                                created_at_ms: now_ms,
                            },
                            &cache_dir,
                            settings.cache_limit_gb,
                        )
                        .await
                        .map_err(|e| {
                            AppError::internal(format!("Failed to record RAW cache: {e}"))
                        })?;

                    Ok(decoder_str)
                })
                .await?
            }
        };

        let meta = tokio::fs::metadata(&jpeg_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to stat demosaiced JPEG: {e}")))?;
        let etag = format!("\"{stem}-raw-{}-{}\"", meta.len(), modified_ns(&meta));
        let dl_name = if want_download {
            let raw_stem = Path::new(&raw_file.rel_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("raw");
            Some(sanitize_download_filename(&format!("{raw_stem}.jpg")))
        } else {
            None
        };

        return serve_file_slice_with_range(
            ServeSliceOptions {
                path: &jpeg_path,
                slice_offset: 0,
                slice_len: meta.len(),
                content_type: "image/jpeg",
                etag: &etag,
                // Revalidate (cheap 304) so an edited original never shows a day-old conversion.
                cache_control: Some("private, no-cache"),
                download_filename: dl_name.as_deref(),
                extra_header: Some(("X-TruongPhoto-Decoder", decoder_name.trim())),
            },
            &req_headers,
        )
        .await;
    }

    let target_file = if let Some(role_str) = query.file_role.as_deref() {
        let parsed_role = role_str
            .parse::<FileRole>()
            .map_err(|_| AppError::validation("Invalid file_role parameter."))?;
        files
            .iter()
            .find(|f| f.file_role == parsed_role && !f.is_missing)
            .ok_or_else(|| AppError::not_found("Requested file role not found for asset."))?
    } else {
        files
            .iter()
            .find(|f| f.file_role == FileRole::Primary && !f.is_missing)
            .or_else(|| files.iter().find(|f| !f.is_missing))
            .ok_or_else(|| AppError::not_found("No physical media file available."))?
    };

    let src_path = resolve_asset_file_path_async(&folder, target_file).await?;
    let meta = tokio::fs::metadata(&src_path)
        .await
        .map_err(|e| AppError::internal(format!("Failed to stat original file: {e}")))?;
    // An editor may replace a photo without changing its size or time.
    // The file record keeps the same ID but the media revision advances.
    let etag = format!(
        "\"{}-r{revision}-{}-{}\"",
        target_file.id,
        meta.len(),
        modified_ns(&meta)
    );
    let dl_name = if want_download {
        Some(sanitize_download_filename(&target_file.rel_path))
    } else {
        None
    };

    serve_file_slice_with_range(
        ServeSliceOptions {
            path: &src_path,
            slice_offset: 0,
            slice_len: meta.len(),
            content_type: &target_file.mime_type,
            etag: &etag,
            cache_control: Some("private, no-cache"),
            download_filename: dl_name.as_deref(),
            extra_header: None,
        },
        &req_headers,
    )
    .await
}

/// `GET /api/media/{id}/live-video` (Authenticated + RbacContext; Range streaming for Live Photo, `.livp`, and Motion Photo).
pub async fn get_live_video(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    Query(query): Query<LiveVideoQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let wants_raw = query
        .raw
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let include_trashed = rbac.auth.user.role.can_contribute();
    let scope = rbac.scope.clone();
    let MediaSource {
        asset: (_, files, folder, _),
        settings,
        revision,
    } = media_source(&state, scope, &asset_id, include_trashed).await?;
    let stem = cache_stem(&asset_id, revision);

    // 1. Apple Live Photo companion video file (transcode non-MP4 `.mov` to universal H.264/AAC MP4
    // unless `?raw=1` is requested, with seamless fallback to the raw clip when FFmpeg is absent).
    if let Some(live_file) = files
        .iter()
        .find(|f| f.file_role == FileRole::LiveVideo && !f.is_missing)
    {
        let src_path = resolve_asset_file_path_async(&folder, live_file).await?;
        if !wants_raw && !live_file.extension.eq_ignore_ascii_case("mp4") {
            let cache_dir = PathBuf::from(&settings.cache_dir);
            let p0 = asset_prefix(&asset_id);
            let rel_dir = format!("live/{p0}/{stem}");
            let mp4_path = cache_dir.join(&rel_dir).join("live.mp4");
            let cache_key = format!("live_proxy_mp4:{stem}");

            let mut proxy_ready = cached_file(&mp4_path).await;
            if proxy_ready {
                state.cache_mgr.touch_throttled(&cache_key).await;
            } else {
                let guard = state.cache_mgr.singleflight_lock(&cache_key).await;
                if cached_file(&mp4_path).await {
                    state.cache_mgr.touch_throttled(&cache_key).await;
                    proxy_ready = true;
                } else {
                    let src_clone = src_path.clone();
                    let dst_clone = mp4_path.clone();
                    let cache_mgr = Arc::clone(&state.cache_mgr);
                    let aid = asset_id.clone();
                    let created = finish_cache_write(guard, live_clip_permit(), async move {
                        if let Ok(Ok(size_bytes)) = tokio::task::spawn_blocking(move || {
                            transcode_live_clip_to_mp4(&src_clone, &dst_clone)
                        })
                        .await
                        {
                            let now_ms = Utc::now().timestamp_millis();
                            let _ = cache_mgr
                                .record_and_evict(
                                    LruCacheEntry {
                                        cache_key,
                                        asset_id: Some(aid),
                                        kind: CacheEntryKind::LiveProxy,
                                        rel_path: rel_dir,
                                        size_bytes,
                                        last_accessed_ms: now_ms,
                                        created_at_ms: now_ms,
                                    },
                                    &cache_dir,
                                    settings.cache_limit_gb,
                                )
                                .await;
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    })
                    .await
                    .unwrap_or(false);
                    proxy_ready = created && cached_file(&mp4_path).await;
                }
            }

            if proxy_ready {
                if let Ok(meta) = tokio::fs::metadata(&mp4_path).await {
                    let etag = format!(
                        "\"{}-live-mp4-r{revision}-{}-{}\"",
                        live_file.id,
                        meta.len(),
                        modified_ns(&meta)
                    );
                    return serve_file_slice_with_range(
                        ServeSliceOptions {
                            path: &mp4_path,
                            slice_offset: 0,
                            slice_len: meta.len(),
                            content_type: "video/mp4",
                            etag: &etag,
                            cache_control: Some("private, no-cache"),
                            download_filename: None,
                            extra_header: None,
                        },
                        &req_headers,
                    )
                    .await;
                }
            }
        }

        let meta = tokio::fs::metadata(&src_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to stat live video: {e}")))?;
        let etag = format!(
            "\"{}-live-r{revision}-{}-{}\"",
            live_file.id,
            meta.len(),
            modified_ns(&meta)
        );
        return serve_file_slice_with_range(
            ServeSliceOptions {
                path: &src_path,
                slice_offset: 0,
                slice_len: meta.len(),
                content_type: &live_file.mime_type,
                etag: &etag,
                cache_control: Some("private, no-cache"),
                download_filename: None,
                extra_header: None,
            },
            &req_headers,
        )
        .await;
    }

    let primary = files
        .iter()
        .find(|f| f.file_role == FileRole::Primary && !f.is_missing)
        .or_else(|| files.iter().find(|f| !f.is_missing))
        .ok_or_else(|| AppError::not_found("No physical media file available."))?;

    // 2. Apple `.livp` ZIP archive unpacked on demand into `cache_dir/live/`
    if primary.extension.eq_ignore_ascii_case("livp") {
        let src_path = resolve_asset_file_path_async(&folder, primary).await?;
        let cache_dir = PathBuf::from(&settings.cache_dir);
        let p0 = asset_prefix(&asset_id);
        let rel_dir = format!("live/{p0}/{stem}");
        let entry_dir = cache_dir.join(&rel_dir);
        let video_cache_path = entry_dir.join("live.mov");
        let mp4_cache_path = entry_dir.join("live.mp4");
        let mime_cache_path = entry_dir.join("mime.txt");
        let cache_key = format!("live_proxy:{stem}");

        let mime_type = if cached_file(&video_cache_path).await {
            state.cache_mgr.touch_throttled(&cache_key).await;
            tokio::fs::read_to_string(&mime_cache_path)
                .await
                .unwrap_or_else(|_| "video/quicktime".to_string())
        } else {
            let guard = state.cache_mgr.singleflight_lock(&cache_key).await;
            if cached_file(&video_cache_path).await {
                state.cache_mgr.touch_throttled(&cache_key).await;
                tokio::fs::read_to_string(&mime_cache_path)
                    .await
                    .unwrap_or_else(|_| "video/quicktime".to_string())
            } else {
                let vid_out = video_cache_path.clone();
                let mp4_out = mp4_cache_path.clone();
                let mime_out = mime_cache_path.clone();
                // Limited like the other Live Photo clip conversions.
                let cache_mgr = Arc::clone(&state.cache_mgr);
                let aid = asset_id.clone();
                finish_cache_write(guard, live_clip_permit(), async move {
                    let (bytes_len, mime) = tokio::task::spawn_blocking(move || {
                        let entries = inspect_livp(&src_path)?;
                        let v_entry = entries.video_entry.ok_or_else(|| {
                            truongphoto_media::MediaError::Archive(
                                "livp archive has no inner video".to_string(),
                            )
                        })?;
                        let v_bytes = extract_livp_entry_bytes(&src_path, &v_entry)?;
                        let mime = if v_entry.to_ascii_lowercase().ends_with(".mp4") {
                            "video/mp4"
                        } else {
                            "video/quicktime"
                        };
                        // Write MIME sidecar BEFORE `live.mov` so concurrent cache hits never miss it.
                        atomic_write_bytes_sync(&mime_out, mime.as_bytes())?;
                        atomic_write_bytes_sync(&vid_out, &v_bytes)?;
                        let mut total = (v_bytes.len() + mime.len()) as u64;
                        if mime != "video/mp4" {
                            if let Ok(mp4_len) = transcode_live_clip_to_mp4(&vid_out, &mp4_out) {
                                total = total.saturating_add(mp4_len);
                            }
                        }
                        Ok::<_, truongphoto_media::MediaError>((total, mime.to_string()))
                    })
                    .await
                    .map_err(|e| AppError::internal(format!("livp unpack panicked: {e}")))?
                    .map_err(|e| AppError::not_found(format!("Live video not available: {e}")))?;

                    let now_ms = Utc::now().timestamp_millis();
                    cache_mgr
                        .record_and_evict(
                            LruCacheEntry {
                                cache_key,
                                asset_id: Some(aid),
                                kind: CacheEntryKind::LiveProxy,
                                rel_path: rel_dir,
                                size_bytes: bytes_len,
                                last_accessed_ms: now_ms,
                                created_at_ms: now_ms,
                            },
                            &cache_dir,
                            settings.cache_limit_gb,
                        )
                        .await
                        .map_err(|e| {
                            AppError::internal(format!("Failed to record live cache: {e}"))
                        })?;

                    Ok(mime)
                })
                .await?
            }
        };

        let (serve_path, serve_mime, suffix) = if !wants_raw
            && mime_type.trim() != "video/mp4"
            && cached_file(&mp4_cache_path).await
        {
            (&mp4_cache_path, "video/mp4", "livp-mp4")
        } else {
            (&video_cache_path, mime_type.trim(), "livp-video")
        };

        let meta = tokio::fs::metadata(serve_path)
            .await
            .map_err(|e| AppError::internal(format!("Failed to stat live cache: {e}")))?;
        let etag = format!("\"{stem}-{suffix}-{}-{}\"", meta.len(), modified_ns(&meta));
        return serve_file_slice_with_range(
            ServeSliceOptions {
                path: serve_path,
                slice_offset: 0,
                slice_len: meta.len(),
                content_type: serve_mime,
                etag: &etag,
                cache_control: Some("private, no-cache"),
                download_filename: None,
                extra_header: None,
            },
            &req_headers,
        )
        .await;
    }

    // 3. Android Motion Photo embedded MP4 trailer byte slice
    if let (Some(offset), Some(length)) =
        (primary.embedded_video_offset, primary.embedded_video_length)
    {
        if length > 0 {
            let src_path = resolve_asset_file_path_async(&folder, primary).await?;
            let meta = tokio::fs::metadata(&src_path)
                .await
                .map_err(|e| AppError::internal(format!("Failed to stat motion photo: {e}")))?;
            if offset.saturating_add(length) > meta.len() {
                return Err(AppError::not_found(
                    "Embedded motion video range exceeds file length.",
                ));
            }
            let etag = format!(
                "\"{}-motion-r{revision}-{offset}-{length}-{}\"",
                primary.id,
                modified_ns(&meta)
            );
            return serve_file_slice_with_range(
                ServeSliceOptions {
                    path: &src_path,
                    slice_offset: offset,
                    slice_len: length,
                    content_type: "video/mp4",
                    etag: &etag,
                    cache_control: Some("private, no-cache"),
                    download_filename: None,
                    extra_header: None,
                },
                &req_headers,
            )
            .await;
        }
    }

    Err(AppError::not_found(
        "Asset does not contain a live or motion video stream.",
    ))
}

/// `GET /api/media/{id}/hls/index.m3u8` (Authenticated + RbacContext; singleflight FFmpeg HLS transcode).
pub async fn get_hls_playlist(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath(asset_id): AxumPath<String>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    let scope = rbac.scope.clone();
    let include_trashed = rbac.auth.user.role.can_contribute();
    let MediaSource {
        asset: (summary, files, folder, video_meta),
        settings,
        revision,
    } = media_source(&state, scope, &asset_id, include_trashed).await?;
    let stem = cache_stem(&asset_id, revision);

    if !matches!(summary.kind, AssetKind::Video | AssetKind::LivePhoto) {
        return Err(AppError::not_found("Asset is not a video."));
    }
    let video_file = files
        .iter()
        .find(|f| f.file_role == FileRole::LiveVideo && !f.is_missing)
        .or_else(|| {
            if summary.kind == AssetKind::Video {
                files
                    .iter()
                    .find(|f| f.file_role == FileRole::Primary && !f.is_missing)
            } else {
                None
            }
        })
        .ok_or_else(|| AppError::not_found("No physical video file available."))?;

    let src_path = resolve_asset_file_path_async(&folder, video_file).await?;
    let cache_dir = PathBuf::from(&settings.cache_dir);
    let p0 = asset_prefix(&asset_id);
    let rel_dir = format!("hls/{p0}/{stem}");
    let hls_dir = cache_dir.join(&rel_dir);
    let playlist_path = hls_dir.join("index.m3u8");
    let cache_key = format!("hls_proxy:{stem}");

    if cached_file(&playlist_path).await {
        state.cache_mgr.touch_throttled(&cache_key).await;
    } else {
        let guard = state.cache_mgr.singleflight_lock(&cache_key).await;
        if cached_file(&playlist_path).await {
            state.cache_mgr.touch_throttled(&cache_key).await;
        } else {
            let st = Arc::clone(&state);
            // A video that couldn't be converted isn't run through ffmpeg again on every open
            // (nor by a request that waited for the conversion that just failed).
            if st.cache_mgr.thumb_failed_recently(&cache_key) {
                return Err(AppError::not_found(
                    "This video couldn't be converted for playback. Try again in a few minutes.",
                ));
            }
            let is_hdr = video_meta.as_ref().is_some_and(|vm| vm.is_hdr);
            let duration_ms = video_meta.as_ref().map_or(0, |vm| vm.duration_ms);
            let aid = asset_id;
            finish_cache_write(
                guard,
                state.cache_mgr.acquire_hls_transcode_permit(),
                async move {
                    let hls_out = hls_dir;
                    let total_bytes = tokio::task::spawn_blocking(move || {
                        transcode_to_hls(&src_path, &hls_out, is_hdr, duration_ms)
                    })
                    .await
                    .map_err(|e| AppError::internal(format!("HLS transcode worker panicked: {e}")))?
                    .map_err(|e| {
                        st.cache_mgr.record_thumb_failure(&cache_key);
                        AppError::internal(format!("HLS transcode failed: {e}"))
                    })?;

                    let now_ms = Utc::now().timestamp_millis();
                    st.cache_mgr
                        .record_and_evict(
                            LruCacheEntry {
                                cache_key,
                                asset_id: Some(aid),
                                kind: CacheEntryKind::HlsProxy,
                                rel_path: rel_dir,
                                size_bytes: total_bytes,
                                last_accessed_ms: now_ms,
                                created_at_ms: now_ms,
                            },
                            &cache_dir,
                            settings.cache_limit_gb,
                        )
                        .await
                        .map_err(|e| {
                            AppError::internal(format!("Failed to record HLS cache: {e}"))
                        })?;
                    Ok::<(), AppError>(())
                },
            )
            .await?;
        }
    }

    let playlist = tokio::fs::read_to_string(&playlist_path)
        .await
        .map_err(|e| AppError::internal(format!("Failed to read HLS playlist: {e}")))?;
    let timestamp = tokio::fs::metadata(&playlist_path)
        .await
        .as_ref()
        .map_or(0, modified_ns);
    let etag = format!("\"hls-{stem}-{}-{timestamp}\"", playlist.len());
    if check_etag_match(&req_headers, &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag)
            .header(CACHE_CONTROL, "private, no-cache")
            .body(Body::empty())
            .map_err(|e| AppError::internal(format!("Failed to build 304 HLS response: {e}")));
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(ETAG, etag)
        // Always asked again: its segments can be evicted from the cache and remade.
        .header(CACHE_CONTROL, "private, no-cache")
        .body(Body::from(versioned_playlist(&playlist, revision)))
        .map_err(|e| AppError::internal(format!("Failed to build HLS playlist response: {e}")))
}

/// Strictly validates HLS segment filenames (`seg_DDDD.ts` or `seg_DDDD.m4s`, 4–6 ASCII digits).
fn is_valid_hls_segment(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("seg_") else {
        return false;
    };
    let Some((digits, ext)) = rest.split_once('.') else {
        return false;
    };
    (4..=6).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && matches!(ext, "ts" | "m4s")
}

// The same segment name in two versions of a movie can contain very
// different frames. Keep the cached VOD chunks, but never combine them.
fn versioned_playlist(playlist: &str, revision: i64) -> String {
    let query = format!("?v={revision}");
    let mut out = String::with_capacity(playlist.len());
    for line in playlist.lines() {
        out.push_str(line);
        if is_valid_hls_segment(line) {
            out.push_str(&query);
        }
        out.push('\n');
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct SegmentQuery {
    pub v: Option<i64>,
}

/// `GET /api/media/{id}/hls/{segment}` (Authenticated + RbacContext; strict segment filename validation).
pub async fn get_hls_segment(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    AxumPath((asset_id, segment)): AxumPath<(String, String)>,
    Query(query): Query<SegmentQuery>,
    req_headers: HeaderMap,
) -> Result<Response, AppError> {
    if !is_valid_hls_segment(&segment) {
        return Err(AppError::not_found("Invalid HLS segment name."));
    }

    let scope = rbac.scope.clone();
    let include_trashed = rbac.auth.user.role.can_contribute();
    let aid_lookup = asset_id.clone();
    let location = state
        .db
        .read(move |conn| repo::assets::stream_location(conn, &scope, &aid_lookup, include_trashed))
        .await?
        .ok_or_else(|| AppError::not_found("Asset not found."))?;
    if query.v.is_some_and(|v| v != location.revision) {
        return Err(AppError::not_found(
            "The video changed. Reopen it to resume playback.",
        ));
    }
    let cache_dir = location
        .directory
        .map(PathBuf::from)
        .unwrap_or_else(|| state.default_paths.cache_dir.clone());
    let stem = cache_stem(&asset_id, location.revision);
    let segment_path = cache_dir
        .join("hls")
        .join(asset_prefix(&asset_id))
        .join(&stem)
        .join(&segment);
    let meta = tokio::fs::metadata(&segment_path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .ok_or_else(|| AppError::not_found("HLS segment not found."))?;
    let cache_key = format!("hls_proxy:{stem}");
    state.cache_mgr.touch_throttled(&cache_key).await;

    let mime = if segment.ends_with(".m4s") {
        "video/iso.segment"
    } else {
        "video/mp2t"
    };
    let etag = format!("\"{stem}-{segment}-{}-{}\"", meta.len(), modified_ns(&meta));
    let policy = if query.v.is_some() {
        "private, max-age=86400"
    } else {
        "private, no-cache"
    };

    serve_file_slice_with_range(
        ServeSliceOptions {
            path: &segment_path,
            slice_offset: 0,
            slice_len: meta.len(),
            content_type: mime,
            etag: &etag,
            cache_control: Some(policy),
            download_filename: None,
            extra_header: None,
        },
        &req_headers,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_the_viewer_cancels_only_queued_media_work() {
        use tokio::sync::{oneshot, Mutex, Semaphore};
        let slots = Arc::new(Semaphore::new(1));
        let key = Arc::new(Mutex::new(()));
        let (started, active) = oneshot::channel();
        let (finish, wait) = oneshot::channel();
        let (done, recorded) = oneshot::channel();
        let request = tokio::spawn(finish_cache_write(
            key.clone().lock_owned().await,
            {
                let slots = slots.clone();
                async move { slots.acquire_owned().await.ok() }
            },
            async move {
                started.send(()).unwrap();
                wait.await.unwrap();
                done.send(()).unwrap();
                Ok(())
            },
        ));
        active.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(key.try_lock().is_err());
        assert_eq!(slots.available_permits(), 0);

        // Another, still queued image is skipped if its viewer closes too.
        let queued = Arc::new(Mutex::new(()));
        let (started, never) = oneshot::channel();
        tokio::select! {
            biased;
            _ = finish_cache_write(
                queued.clone().lock_owned().await,
                async { slots.clone().acquire_owned().await.ok() },
                async move {
                    started.send(()).unwrap();
                    Ok(())
                }
            ) => panic!("no free slot"),
            () = std::future::ready(()) => {}
        }
        assert!(queued.try_lock().is_ok());
        finish.send(()).unwrap();
        recorded.await.unwrap();
        assert!(never.await.is_err());
        let _after = key.lock().await;
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn edited_movies_do_not_reuse_previous_segments_or_conversion_paths() {
        let raw="#EXTM3U\r\n#EXTINF:2.5,\r\nseg_0000.ts\r\n#EXTINF:1.3,\r\nseg_10000.m4s\r\n#EXT-X-ENDLIST\r\n";
        let fresh = versioned_playlist(raw, 4);
        assert_eq!(fresh,"#EXTM3U\n#EXTINF:2.5,\nseg_0000.ts?v=4\n#EXTINF:1.3,\nseg_10000.m4s?v=4\n#EXT-X-ENDLIST\n");
        assert_ne!(versioned_playlist(raw, 0), fresh);
        assert_eq!(cache_stem("sample", 0), "sample");
        assert_eq!(cache_stem("sample", 1), "sample-r1");
        assert_eq!(preview_name("sample", 1), "sample-r1.webp");
    }
}
