use crate::error::{DbError, DbResult};
use crate::rbac_sql;
use crate::repo::{bool_to_int, folders, now_ms, tags, to_sql_err, with_savepoint};
use base64::Engine as _;
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension, Row};
use std::collections::{HashMap, HashSet};
use truongphoto_core::models::{
    AssetDetail, AssetFileView, AssetKind, AssetSummary, FileRole, FolderRecord, PhotoMetaView,
    PlaybackInfo, PlaybackMode, TimelineBucket, TimelineLayoutResponse, UpdateOverridesRequest,
    UserOverridesView, VideoMetaView,
};
use truongphoto_core::rbac::RbacScope;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

/// Query filters and pagination parameters for `list_assets`.
#[derive(Debug, Clone)]
pub struct AssetListQuery {
    pub folder_id: Option<String>,
    /// Optional nested subfolder prefix inside `folder_id` (e.g. `"2026/hikes/album"`).
    pub path_prefix: Option<String>,
    pub favorite: Option<bool>,
    pub before_ms: Option<i64>,
    pub cursor: Option<String>,
    pub limit: usize,
    /// When `true` (default), collapses multi-version stacks to their top-ranked visible cover.
    pub collapse_stacks: bool,
    /// Only photos with a face of this person (the person's page).
    pub person_id: Option<String>,
}

impl Default for AssetListQuery {
    fn default() -> Self {
        Self {
            folder_id: None,
            path_prefix: None,
            favorite: None,
            before_ms: None,
            cursor: None,
            limit: DEFAULT_LIMIT,
            collapse_stacks: true,
            person_id: None,
        }
    }
}

/// Logical trashed asset and its physical files prepared for permanent purge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeCandidate {
    pub asset_id: String,
    pub deleted_at_ms: i64,
    pub purge_claim: i64,
    pub folder_id: String,
    pub folder_root_path: String,
    pub folder_volume_uuid: Option<String>,
    pub allow_disk_delete: bool,
    pub is_offline: bool,
    pub thumb_rel_path: Option<String>,
    pub files: Vec<AssetFileView>,
}

pub(crate) const ASSET_SUMMARY_COLUMNS: &str = "
    v.id,
    v.folder_id,
    v.kind,
    v.effective_capture_at_ms,
    v.width,
    v.height,
    v.effective_duration_ms,
    v.aspect_ratio,
    v.is_favorite,
    v.deleted_at_ms,
    v.thumb_rel_path,
    v.thumb_ready,
    v.effective_title,
    v.effective_rating,
    v.effective_gps_lat,
    v.effective_gps_lon,
    v.effective_geo_city,
    v.effective_geo_country,
    v.camera_model,
    v.stack_group_id,
    v.stack_role
";

pub(crate) fn row_to_asset_summary(row: &Row<'_>) -> rusqlite::Result<AssetSummary> {
    let kind_str: String = row.get(2)?;
    let kind = kind_str
        .parse::<AssetKind>()
        .map_err(|e| to_sql_err(e, 2))?;
    let width: Option<i64> = row.get(4)?;
    let height: Option<i64> = row.get(5)?;
    let rating: Option<i64> = row.get(13)?;
    let stack_role: Option<String> = row.get(20)?;
    let stack_has_edited = stack_role.as_deref() == Some("edited");
    let stack_has_raw = kind == AssetKind::RawJpgStack || stack_role.as_deref() == Some("raw");

    let thumb_rel_path: Option<String> = row.get(10)?;
    let thumb_ready = row.get::<_, i64>(11)? != 0;
    // Reuse the timeline URL in chat and search. An absent thumbnail
    // needs a revalidating URL until the server has created the file.
    let thumb_v = thumb_rel_path
        .as_deref()
        .filter(|path| thumb_ready && !path.is_empty())
        .map(thumb_version);

    Ok(AssetSummary {
        id: row.get(0)?,
        folder_id: row.get(1)?,
        kind,
        capture_at_ms: row.get(3)?,
        width: width.and_then(|v| u32::try_from(v).ok()),
        height: height.and_then(|v| u32::try_from(v).ok()),
        duration_ms: row.get(6)?,
        aspect_ratio: row.get(7)?,
        is_favorite: row.get::<_, i64>(8)? != 0,
        deleted_at_ms: row.get(9)?,
        thumb_rel_path,
        thumb_v,
        thumb_ready,
        title: row.get(12)?,
        rating: rating.and_then(|v| u8::try_from(v).ok()),
        gps_lat: row.get(14)?,
        gps_lon: row.get(15)?,
        geo_city: row.get(16)?,
        geo_country: row.get(17)?,
        camera_model: row.get(18)?,
        stack_group_id: row.get(19)?,
        stack_role,
        stack_count: 1,
        stack_has_edited,
        stack_has_raw,
    })
}

fn row_to_asset_file(row: &Row<'_>) -> rusqlite::Result<AssetFileView> {
    let role_str: String = row.get(4)?;
    let file_role = role_str.parse::<FileRole>().map_err(|e| to_sql_err(e, 4))?;
    let file_size: i64 = row.get(7)?;
    let emb_off: Option<i64> = row.get(11)?;
    let emb_len: Option<i64> = row.get(12)?;

    Ok(AssetFileView {
        id: row.get(0)?,
        asset_id: row.get(1)?,
        folder_id: row.get(2)?,
        rel_path: row.get(3)?,
        file_role,
        mime_type: row.get(5)?,
        extension: row.get(6)?,
        file_size: u64::try_from(file_size).unwrap_or(0),
        mtime_ms: row.get(8)?,
        partial_blake3: row.get(9)?,
        content_blake3: row.get(14)?,
        rescan_required: row.get(15)?,
        content_identifier: row.get(10)?,
        embedded_video_offset: emb_off.and_then(|v| u64::try_from(v).ok()),
        embedded_video_length: emb_len.and_then(|v| u64::try_from(v).ok()),
        is_missing: row.get::<_, i64>(13)? != 0,
    })
}

pub(super) fn load_asset_files(conn: &Connection, asset_id: &str) -> DbResult<Vec<AssetFileView>> {
    let mut stmt = conn.prepare_cached(
        "SELECT
            id, asset_id, folder_id, rel_path, file_role, mime_type, extension,
            file_size, mtime_ms, partial_blake3, content_identifier,
            embedded_video_offset, embedded_video_length, is_missing, content_blake3, rescan_required
         FROM asset_files
         WHERE asset_id = ?1
         ORDER BY CASE file_role
            WHEN 'primary' THEN 0
            WHEN 'raw' THEN 1
            WHEN 'jpeg_companion' THEN 2
            WHEN 'live_video' THEN 3
            ELSE 4
         END, rel_path ASC",
    )?;
    let rows = stmt.query_map(params![asset_id], row_to_asset_file)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn load_photo_meta(conn: &Connection, asset_id: &str) -> DbResult<Option<PhotoMetaView>> {
    let row = conn
        .query_row(
            "SELECT
                camera_make, camera_model, lens_model, focal_length_mm, focal_length_35mm,
                aperture_f, shutter_speed_sec, iso, orientation, color_space,
                gps_lat, gps_lon, gps_alt_m, geo_city, geo_admin1, geo_country,
                geo_country_code, taken_at_ms, software, exif_modified_at_ms, taken_at_has_subsec
             FROM deterministic_photo_meta
             WHERE asset_id = ?1",
            params![asset_id],
            |row| {
                let fl35: Option<i64> = row.get(4)?;
                let iso: Option<i64> = row.get(7)?;
                let orientation: Option<i64> = row.get(8)?;
                Ok(PhotoMetaView {
                    camera_make: row.get(0)?,
                    camera_model: row.get(1)?,
                    lens_model: row.get(2)?,
                    focal_length_mm: row.get(3)?,
                    focal_length_35mm: fl35.and_then(|v| u32::try_from(v).ok()),
                    aperture_f: row.get(5)?,
                    shutter_speed_sec: row.get(6)?,
                    iso: iso.and_then(|v| u32::try_from(v).ok()),
                    orientation: orientation.and_then(|v| u16::try_from(v).ok()),
                    color_space: row.get(9)?,
                    gps_lat: row.get(10)?,
                    gps_lon: row.get(11)?,
                    gps_alt_m: row.get(12)?,
                    geo_city: row.get(13)?,
                    geo_admin1: row.get(14)?,
                    geo_country: row.get(15)?,
                    geo_country_code: row.get(16)?,
                    taken_at_ms: row.get(17)?,
                    software: row.get(18)?,
                    exif_modified_at_ms: row.get(19)?,
                    taken_at_has_subsec: row.get::<_, i64>(20)? != 0,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn load_video_meta(conn: &Connection, asset_id: &str) -> DbResult<Option<VideoMetaView>> {
    let row = conn
        .prepare_cached(
            "SELECT
                duration_ms, video_codec, audio_codec, fps, bitrate_bps, bit_depth,
                color_transfer, color_primaries, is_hdr, rotation,
                gps_lat, gps_lon, geo_city, geo_admin1, geo_country, geo_country_code,
                taken_at_ms
             FROM deterministic_video_meta
             WHERE asset_id = ?1",
        )?
        .query_row(params![asset_id], |row| {
            let bitrate: Option<i64> = row.get(4)?;
            let bit_depth: Option<i64> = row.get(5)?;
            Ok(VideoMetaView {
                duration_ms: row.get(0)?,
                video_codec: row.get(1)?,
                audio_codec: row.get(2)?,
                fps: row.get(3)?,
                bitrate_bps: bitrate.and_then(|v| u64::try_from(v).ok()),
                bit_depth: bit_depth.and_then(|v| u8::try_from(v).ok()),
                color_transfer: row.get(6)?,
                color_primaries: row.get(7)?,
                is_hdr: row.get::<_, i64>(8)? != 0,
                rotation: row.get::<_, Option<i32>>(9)?.unwrap_or(0),
                gps_lat: row.get(10)?,
                gps_lon: row.get(11)?,
                geo_city: row.get(12)?,
                geo_admin1: row.get(13)?,
                geo_country: row.get(14)?,
                geo_country_code: row.get(15)?,
                taken_at_ms: row.get(16)?,
            })
        })
        .optional()?;
    Ok(row)
}

fn load_user_overrides(conn: &Connection, asset_id: &str) -> DbResult<Option<UserOverridesView>> {
    let row = conn
        .query_row(
            "SELECT
                title, description, capture_at_ms, gps_lat, gps_lon,
                geo_city, geo_admin1, geo_country, geo_country_code,
                rating, updated_by, updated_at_ms
             FROM user_overrides
             WHERE asset_id = ?1",
            params![asset_id],
            |row| {
                let rating: Option<i64> = row.get(9)?;
                Ok(UserOverridesView {
                    title: row.get(0)?,
                    description: row.get(1)?,
                    capture_at_ms: row.get(2)?,
                    gps_lat: row.get(3)?,
                    gps_lon: row.get(4)?,
                    geo_city: row.get(5)?,
                    geo_admin1: row.get(6)?,
                    geo_country: row.get(7)?,
                    geo_country_code: row.get(8)?,
                    rating: rating.and_then(|v| u8::try_from(v).ok()),
                    updated_by: row.get(10)?,
                    updated_at_ms: row.get(11)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn is_raw_extension(ext: &str) -> bool {
    matches!(
        ext.trim().to_ascii_lowercase().as_str(),
        "cr3"
            | "cr2"
            | "nef"
            | "nrw"
            | "arw"
            | "srf"
            | "dng"
            | "raf"
            | "orf"
            | "rw2"
            | "pef"
            | "srw"
            | "iiq"
            | "3fr"
    )
}

/// Constructs client playback and rendition URLs from asset metadata.
pub fn build_playback_info(
    asset_id: &str,
    kind: AssetKind,
    files: &[AssetFileView],
    video_meta: Option<&VideoMetaView>,
) -> PlaybackInfo {
    let has_raw = kind == AssetKind::RawJpgStack
        || files
            .iter()
            .any(|f| f.file_role == FileRole::Raw || is_raw_extension(&f.extension));

    let live_video_url = matches!(kind, AssetKind::LivePhoto | AssetKind::MotionPhoto)
        .then(|| format!("/api/media/{asset_id}/live-video"));

    let (mode, direct_url, hls_url) = if kind == AssetKind::Video {
        let primary = files
            .iter()
            .find(|f| f.file_role == FileRole::Primary)
            .or_else(|| files.first());
        // Only MP4/M4V with 8-bit SDR H.264 video and browser-safe audio (AAC/MP3/none) are universally
        // playable across desktop browsers AND iOS Safari/Mobile WebKit; route WebM & exotic audio to HLS.
        let container_ok = primary
            .map(|f| {
                matches!(
                    f.extension.trim().to_ascii_lowercase().as_str(),
                    "mp4" | "m4v"
                )
            })
            .unwrap_or(false);
        let codec_ok = video_meta
            .and_then(|vm| vm.video_codec.as_deref())
            .map(|c| matches!(c.trim().to_ascii_lowercase().as_str(), "h264" | "avc1"))
            .unwrap_or(false);
        let audio_ok = video_meta
            .and_then(|vm| vm.audio_codec.as_deref())
            .map(|a| {
                let low = a.trim().to_ascii_lowercase();
                low.is_empty() || matches!(low.as_str(), "aac" | "mp3" | "mp4a")
            })
            .unwrap_or(true);
        let sdr_8bit = video_meta
            .map(|vm| !vm.is_hdr && vm.bit_depth.unwrap_or(8) <= 8)
            .unwrap_or(false);

        if container_ok && codec_ok && audio_ok && sdr_8bit {
            (
                PlaybackMode::Direct,
                Some(format!("/api/media/{asset_id}/original")),
                None,
            )
        } else {
            (
                PlaybackMode::Hls,
                None,
                Some(format!("/api/media/{asset_id}/hls/index.m3u8")),
            )
        }
    } else {
        (PlaybackMode::Image, None, None)
    };

    PlaybackInfo {
        mode,
        direct_url,
        hls_url,
        live_video_url,
        has_raw,
        preview_url: format!("/api/media/{asset_id}/preview"),
        thumb_url: format!("/api/media/{asset_id}/thumb"),
        original_url: format!("/api/media/{asset_id}/original"),
    }
}

pub(crate) fn parse_cursor(cursor: &str) -> DbResult<(i64, String)> {
    let Some((ts_str, id)) = cursor.split_once(':') else {
        return Err(DbError::InvalidArgument("invalid asset cursor".to_string()));
    };
    if id.is_empty() {
        return Err(DbError::InvalidArgument("invalid asset cursor".to_string()));
    }
    let ts = ts_str
        .parse::<i64>()
        .map_err(|_| DbError::InvalidArgument("invalid asset cursor timestamp".to_string()))?;
    Ok((ts, id.to_string()))
}

pub(crate) const ASSET_SUMMARY_JOIN_COLUMNS: &str = "
    a.id,
    a.folder_id,
    a.kind,
    COALESCE(o.capture_at_ms, p.taken_at_ms, v.taken_at_ms, a.capture_at_ms) AS effective_capture_at_ms,
    a.width,
    a.height,
    COALESCE(v.duration_ms, a.duration_ms) AS effective_duration_ms,
    a.aspect_ratio,
    a.is_favorite,
    a.deleted_at_ms,
    a.thumb_rel_path,
    a.thumb_ready,
    o.title AS effective_title,
    o.rating AS effective_rating,
    COALESCE(o.gps_lat, p.gps_lat, v.gps_lat) AS effective_gps_lat,
    COALESCE(o.gps_lon, p.gps_lon, v.gps_lon) AS effective_gps_lon,
    COALESCE(o.geo_city, p.geo_city, v.geo_city) AS effective_geo_city,
    COALESCE(o.geo_country, p.geo_country, v.geo_country) AS effective_geo_country,
    p.camera_model,
    a.stack_group_id,
    a.stack_role
";

fn escape_like_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 2);
    for ch in prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push_str("/%");
    out
}

/// Appends active/RBAC/folder/subfolder/favorite scope clauses for table alias `alias`.
fn append_scope_clauses(
    alias: &str,
    scope: &RbacScope,
    folder_id: Option<&str>,
    path_prefix_like: Option<&str>,
    favorite: Option<bool>,
    params: &mut Vec<Value>,
    clauses: &mut Vec<String>,
) {
    clauses.push(format!("{alias}.deleted_at_ms IS NULL"));
    clauses.push(format!("{alias}.is_hidden = 0"));
    clauses.push(rbac_sql::folder_clause(alias, scope, params));

    if let Some(fid) = folder_id {
        let idx = params.len() + 1;
        params.push(Value::Text(fid.to_string()));
        clauses.push(format!("{alias}.folder_id = ?{idx}"));
    }

    if let Some(like_pattern) = path_prefix_like {
        let idx = params.len() + 1;
        params.push(Value::Text(like_pattern.to_string()));
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM asset_files af_p WHERE af_p.id = {alias}.primary_file_id AND af_p.is_missing = 0 AND af_p.rel_path LIKE ?{idx} ESCAPE '\\')"
        ));
    }

    if let Some(fav) = favorite {
        let idx = params.len() + 1;
        params.push(Value::Integer(i64::from(fav)));
        clauses.push(format!("{alias}.is_favorite = ?{idx}"));
    }
}

/// Appends the deterministic, RBAC-safe stack-collapse predicate for table alias `a`
/// (assuming `p` = `deterministic_photo_meta` and `af` = primary `asset_files` are joined).
fn append_stack_collapse_clause(
    scope: &RbacScope,
    folder_id: Option<&str>,
    path_prefix_like: Option<&str>,
    favorite: Option<bool>,
    mut sub_clauses: Vec<String>,
    params: &mut Vec<Value>,
    clauses: &mut Vec<String>,
) {
    // Unfiltered full-library view: the cover of every stack is kept up to date in
    // `stack_covers` by triggers (migration 0014), using exactly the rule below.
    if matches!(scope, RbacScope::AdminAll)
        && folder_id.is_none()
        && path_prefix_like.is_none()
        && favorite.is_none()
        && sub_clauses.is_empty()
    {
        clauses.push(
            "(a.stack_group_id IS NULL OR EXISTS (
                SELECT 1 FROM stack_covers sc
                WHERE sc.stack_group_id = a.stack_group_id AND sc.asset_id = a.id
            ))"
            .to_string(),
        );
        return;
    }
    sub_clauses.push("a2.stack_group_id = a.stack_group_id".to_string());
    sub_clauses.push("a2.id != a.id".to_string());
    append_scope_clauses(
        "a2",
        scope,
        folder_id,
        path_prefix_like,
        favorite,
        params,
        &mut sub_clauses,
    );
    let sub_where = sub_clauses.join(" AND ");
    clauses.push(format!(
        "(a.stack_group_id IS NULL OR NOT EXISTS (
            SELECT 1
            FROM assets a2
            LEFT JOIN deterministic_photo_meta p2 ON p2.asset_id = a2.id
            LEFT JOIN asset_files af2 ON af2.id = a2.primary_file_id
            WHERE {sub_where}
              AND (
                  a2.stack_rank > a.stack_rank
                  OR (
                      a2.stack_rank = a.stack_rank
                      AND (
                          COALESCE(p2.exif_modified_at_ms, af2.mtime_ms, a2.capture_at_ms)
                              > COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms)
                          OR (
                              COALESCE(p2.exif_modified_at_ms, af2.mtime_ms, a2.capture_at_ms)
                                  = COALESCE(p.exif_modified_at_ms, af.mtime_ms, a.capture_at_ms)
                              AND a2.id > a.id
                          )
                      )
                  )
              )
        ))"
    ));
}

#[inline]
fn year_month_from_unix_ms(ms: i64) -> (i32, u32) {
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m)
}

/// Builds the shared `WHERE` clause (RBAC, folder, subfolder, favorite, `before_ms`, stack
/// collapse) for timeline listings. Returns `None` when the requested folder is not visible.
pub(crate) fn build_asset_list_filter(
    scope: &RbacScope,
    query: &AssetListQuery,
) -> DbResult<Option<(Vec<Value>, String)>> {
    if let Some(folder_id) = &query.folder_id {
        if !scope.allows_folder(folder_id) {
            return Ok(None);
        }
    }

    let path_prefix_norm = match query.path_prefix.as_deref() {
        Some(raw) => crate::repo::stacks::normalize_subfolder_prefix(raw)?,
        None => None,
    };
    let path_prefix_like = path_prefix_norm.as_deref().map(escape_like_prefix);

    let mut base_params: Vec<Value> = Vec::new();
    let mut where_clauses: Vec<String> = Vec::new();
    append_scope_clauses(
        "a",
        scope,
        query.folder_id.as_deref(),
        path_prefix_like.as_deref(),
        query.favorite,
        &mut base_params,
        &mut where_clauses,
    );

    // Elect a cover from *matching* versions. The library cover may not
    // contain this person, or it may fall outside the selected dates.
    // Reuse each numbered parameter for both sides of the comparison.
    let mut matching_versions = Vec::new();
    if let Some(before_ms) = query.before_ms {
        let idx = base_params.len() + 1;
        base_params.push(Value::Integer(before_ms));
        where_clauses.push(format!("a.capture_at_ms <= ?{idx}"));
        if query.collapse_stacks {
            matching_versions.push(format!("a2.capture_at_ms <= ?{idx}"));
        }
    }

    if let Some(person_id) = &query.person_id {
        let idx = base_params.len() + 1;
        base_params.push(Value::Text(person_id.clone()));
        where_clauses.push(format!(
            "a.id IN (SELECT f.asset_id FROM faces f WHERE f.person_id = ?{idx} AND f.ignored = 0)"
        ));
        if query.collapse_stacks {
            matching_versions.push(format!(
                "EXISTS (SELECT 1 FROM faces f2 WHERE f2.person_id = ?{idx}
                         AND f2.asset_id = a2.id AND f2.ignored = 0)"
            ));
        }
    }

    if query.collapse_stacks {
        append_stack_collapse_clause(
            scope,
            query.folder_id.as_deref(),
            path_prefix_like.as_deref(),
            query.favorite,
            matching_versions,
            &mut base_params,
            &mut where_clauses,
        );
    }

    Ok(Some((base_params, where_clauses.join(" AND "))))
}

/// Count the same visible rows as the page query using the per-folder
/// totals maintained by migration 21. With stacks collapsed, subtract only
/// the additional visible members in each group. A global cover can be
/// outside a viewer's folders or outside Favorites, so apply those filters
/// before grouping. Both parts of the count share a single SQLite snapshot.
fn count_by_facets(
    conn: &Connection,
    scope: &RbacScope,
    folder_id: Option<&str>,
    favorite: Option<bool>,
    collapse: bool,
) -> DbResult<i64> {
    let mut params = Vec::new();
    let mut folders = rbac_sql::folder_clause("a", scope, &mut params);
    if let Some(id) = folder_id {
        params.push(Value::Text(id.to_owned()));
        folders.push_str(&format!(" AND a.folder_id = ?{}", params.len()));
    }
    let (amount, stack_filter) = match favorite {
        Some(true) => ("favorites", "AND a.is_favorite = 1"),
        Some(false) => ("items - favorites", "AND a.is_favorite = 0"),
        None => ("items", ""),
    };
    let mut sql = format!("SELECT COALESCE(SUM({amount}), 0) FROM chat_facets a WHERE {folders}");
    if collapse {
        // idx_assets_stack_group only contains active stacked rows. Avoid
        // looking through ordinary files, even for a library with no stacks.
        sql = format!(
            "SELECT ({sql}) - COALESCE((
                SELECT SUM(n - 1) FROM (
                    SELECT COUNT(*) AS n FROM assets a
                    WHERE a.stack_group_id IS NOT NULL AND a.deleted_at_ms IS NULL
                      AND a.is_hidden = 0 AND {folders} {stack_filter}
                    GROUP BY a.stack_group_id
                )
             ), 0)"
        );
    }
    Ok(conn.query_row(&sql, params_from_iter(params), |row| row.get(0))?)
}

/// Lists visible assets with effective metadata overrides. The total
/// includes previous pages, even when a keyset cursor is supplied.
pub fn list_assets(
    conn: &Connection,
    scope: &RbacScope,
    query: &AssetListQuery,
) -> DbResult<(Vec<AssetSummary>, Option<String>, i64)> {
    let limit = if query.limit == 0 {
        DEFAULT_LIMIT
    } else {
        query.limit.min(MAX_LIMIT)
    };

    let Some((base_params, base_where)) = build_asset_list_filter(scope, query)? else {
        return Ok((Vec::new(), None, 0));
    };
    let total_count =
        if query.path_prefix.is_none() && query.before_ms.is_none() && query.person_id.is_none() {
            count_by_facets(
                conn,
                scope,
                query.folder_id.as_deref(),
                query.favorite,
                query.collapse_stacks,
            )?
        } else {
            // Only the scoped stack comparison needs metadata. Expanded
            // versions can count the matches without joining file details.
            let joins = if query.collapse_stacks {
                "LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
                 LEFT JOIN asset_files af ON af.id = a.primary_file_id"
            } else {
                ""
            };
            let sql = format!("SELECT COUNT(*) FROM assets a {joins} WHERE {base_where}");
            conn.query_row(&sql, params_from_iter(&base_params), |row| row.get(0))?
        };

    let mut page_params = base_params;
    let mut page_where = base_where;
    if let Some(cursor) = &query.cursor {
        let (cursor_ts, cursor_id) = parse_cursor(cursor)?;
        let ts_idx = page_params.len() + 1;
        let id_idx = page_params.len() + 2;
        page_params.push(Value::Integer(cursor_ts));
        page_params.push(Value::Text(cursor_id));
        page_where = format!("{page_where} AND (a.capture_at_ms, a.id) < (?{ts_idx}, ?{id_idx})");
    }

    let limit_idx = page_params.len() + 1;
    page_params.push(Value::Integer((limit + 1) as i64));

    let list_sql = format!(
        "SELECT {ASSET_SUMMARY_JOIN_COLUMNS}, a.capture_at_ms AS cursor_capture_at_ms
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {page_where}
         ORDER BY a.capture_at_ms DESC, a.id DESC
         LIMIT ?{limit_idx}"
    );

    let mut stmt = conn.prepare(&list_sql)?;
    let mut rows_with_cursor: Vec<(AssetSummary, i64)> = stmt
        .query_map(params_from_iter(page_params), |row| {
            let summary = row_to_asset_summary(row)?;
            let raw_capture_at_ms: i64 = row.get(21)?;
            Ok((summary, raw_capture_at_ms))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let next_cursor = if rows_with_cursor.len() > limit {
        rows_with_cursor.truncate(limit);
        rows_with_cursor
            .last()
            .map(|(item, raw_ts)| format!("{raw_ts}:{}", item.id))
    } else {
        None
    };
    let mut items: Vec<AssetSummary> = rows_with_cursor.into_iter().map(|(s, _)| s).collect();
    crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut items)?;

    Ok((items, next_cursor, total_count))
}

/// Returns a compact index of every timeline tile matching `query` (cursor and limit ignored),
/// ordered newest-first exactly like [`list_assets`].
pub fn list_timeline_layout(
    conn: &Connection,
    scope: &RbacScope,
    query: &AssetListQuery,
) -> DbResult<TimelineLayoutResponse> {
    let Some((params, where_sql)) = build_asset_list_filter(scope, query)? else {
        return Ok(TimelineLayoutResponse {
            ids_fingerprint: format!("{LAYOUT_HASH_SEED:016x}"),
            ..Default::default()
        });
    };

    collect_layout(
        conn,
        scope,
        params,
        &where_sql,
        LayoutSource::Timeline {
            person_id: query.person_id.as_deref(),
        },
    )
}

/// Albums show every included version and use their own order, including capture overrides.
pub(super) fn album_layout(
    conn: &Connection,
    scope: &RbacScope,
    album_id: &str,
    order: &str,
) -> DbResult<TimelineLayoutResponse> {
    let mut params = vec![Value::Text(album_id.to_string())];
    let visible = rbac_sql::folder_clause("a", scope, &mut params);
    let filter =
        format!("aa.album_id = ?1 AND a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {visible}");
    collect_layout(
        conn,
        scope,
        params,
        &filter,
        LayoutSource::Album { album_id, order },
    )
}

enum LayoutSource<'a> {
    Timeline { person_id: Option<&'a str> },
    Album { album_id: &'a str, order: &'a str },
}

fn collect_layout(
    conn: &Connection,
    scope: &RbacScope,
    params: Vec<Value>,
    where_sql: &str,
    source: LayoutSource<'_>,
) -> DbResult<TimelineLayoutResponse> {
    // Stack badges for every visible group in one pass (an IN list could exceed SQLite's
    // variable limit on large libraries).
    let mut stack_params: Vec<Value> = Vec::new();
    let mut stack_filter = rbac_sql::folder_clause("a", scope, &mut stack_params);
    // Limit badges to relevant stacks, but include all visible versions in each count.
    let (from, order_by) = match source {
        LayoutSource::Timeline { person_id } => {
            if let Some(person_id) = person_id {
                let idx = stack_params.len() + 1;
                stack_params.push(Value::Text(person_id.to_owned()));
                stack_filter.push_str(&format!(
                    " AND a.stack_group_id IN (
                        SELECT m.stack_group_id FROM faces f JOIN assets m ON m.id = f.asset_id
                        WHERE f.person_id = ?{idx} AND f.ignored = 0
                          AND m.stack_group_id IS NOT NULL AND m.is_hidden = 0 AND m.deleted_at_ms IS NULL
                    )"
                ));
            }
            ("assets a", "a.capture_at_ms DESC, a.id DESC")
        }
        LayoutSource::Album { album_id, order } => {
            let idx = stack_params.len() + 1;
            stack_params.push(Value::Text(album_id.to_owned()));
            stack_filter.push_str(&format!(
                " AND a.stack_group_id IN (
                    SELECT m.stack_group_id FROM album_assets x JOIN assets m ON m.id = x.asset_id
                    WHERE x.album_id = ?{idx}
                      AND m.stack_group_id IS NOT NULL AND m.is_hidden = 0 AND m.deleted_at_ms IS NULL
                )"
            ));
            let order_by = match order {
                "capture_asc" => "effective_capture_at_ms ASC, a.id ASC",
                "added_desc" => "aa.added_at_ms DESC, a.id DESC",
                "custom" => "aa.position ASC, aa.added_at_ms ASC, a.id ASC",
                _ => "effective_capture_at_ms DESC, a.id DESC",
            };
            (
                "album_assets aa JOIN assets a ON a.id = aa.asset_id",
                order_by,
            )
        }
    };
    let stack_sql = format!(
        "SELECT
            a.stack_group_id,
            COUNT(*),
            MAX(CASE WHEN a.stack_role = 'edited' THEN 1 ELSE 0 END),
            MAX(CASE WHEN a.stack_role = 'raw' OR a.kind = 'raw_jpg_stack' THEN 1 ELSE 0 END)
         FROM assets a
         WHERE a.stack_group_id IS NOT NULL
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND ({stack_filter})
         GROUP BY a.stack_group_id"
    );
    let mut stack_stats: HashMap<String, (u32, bool, bool)> = HashMap::new();
    {
        let mut stmt = conn.prepare(&stack_sql)?;
        let rows = stmt.query_map(params_from_iter(stack_params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, i64>(3)? != 0,
            ))
        })?;
        for row in rows {
            let (gid, cnt, has_edited, has_raw) = row?;
            stack_stats.insert(
                gid,
                (u32::try_from(cnt).unwrap_or(1).max(1), has_edited, has_raw),
            );
        }
    }

    let sql = format!(
        "SELECT
            a.id,
            COALESCE(o.capture_at_ms, p.taken_at_ms, v.taken_at_ms, a.capture_at_ms) AS effective_capture_at_ms,
            a.width,
            a.height,
            a.aspect_ratio,
            a.kind,
            a.is_favorite,
            COALESCE(v.duration_ms, a.duration_ms),
            o.title,
            a.stack_group_id,
            a.thumb_rel_path,
            a.avg_rgb,
            COALESCE(length(a.thumbhash), 0) > 0
         FROM {from}
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
         ORDER BY {order_by}"
    );

    let mut out = TimelineLayoutResponse::default();
    let mut fingerprint = LAYOUT_HASH_SEED;
    let mut kind_index: HashMap<AssetKind, u8> = HashMap::new();
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        let idx = out.ids.len();
        let width: Option<i64> = row.get(2)?;
        let height: Option<i64> = row.get(3)?;
        let stored_aspect: Option<f64> = row.get(4)?;
        let aspect = stored_aspect
            .filter(|a| a.is_finite() && *a > 0.0)
            .or_else(|| match (width, height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some(w as f64 / h as f64),
                _ => None,
            })
            .map_or(0.0, |a| ((a * 1000.0).round() / 1000.0) as f32);
        let kind_str: String = row.get(5)?;
        let kind = kind_str.parse::<AssetKind>().unwrap_or(AssetKind::Photo);
        let next_code = u8::try_from(kind_index.len()).unwrap_or(u8::MAX);
        let code = *kind_index.entry(kind).or_insert_with(|| {
            out.kind_names.push(kind);
            next_code
        });
        let favorite = row.get::<_, i64>(6)? != 0;
        let duration: Option<i64> = row.get(7)?;
        let title: Option<String> = row.get(8)?;
        let group_id: Option<String> = row.get(9)?;
        let thumb_rel_path: Option<String> = row.get(10)?;
        let avg_rgb: Option<i64> = row.get(11)?;
        let has_hash: bool = row.get(12)?;
        let (stack_count, has_edited, has_raw) = group_id
            .as_deref()
            .and_then(|gid| stack_stats.get(gid).copied())
            .unwrap_or((1, false, false));

        let id: String = row.get(0)?;
        let version = thumb_version(thumb_rel_path.as_deref().unwrap_or(""));
        fingerprint = layout_item_hash(fingerprint, &id, version);
        out.ids.push(id);
        out.capture_at_ms.push(row.get(1)?);
        out.aspect_ratios.push(aspect);
        out.kinds.push(code);
        out.flags.push(
            u8::from(favorite)
                | (u8::from(has_edited) << 1)
                | (u8::from(has_raw) << 2)
                | (u8::from(has_hash) << 3),
        );
        out.stack_counts.push(stack_count);
        // Changes only when the thumbnail file itself is replaced (a new file name), not on
        // every favourite, tag or AI pass, so phones keep their cached thumbnails.
        out.thumb_versions.push(version);
        out.placeholder_colors
            .push(avg_rgb.and_then(|c| u32::try_from(c).ok()));
        if let Some(ms) = duration.filter(|_| kind == AssetKind::Video) {
            out.durations_ms.insert(idx, ms);
        }
        if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
            out.titles.insert(idx, t);
        }
    }
    out.total_count = out.ids.len() as u64;
    out.ids_fingerprint = format!("{fingerprint:016x}");
    Ok(out)
}

/// A short number identifying a thumbnail file (FNV-1a of its path, kept below 2^53 so it
/// survives JavaScript numbers).
pub fn thumb_version(rel_path: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in rel_path.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash & ((1u64 << 53) - 1)) as i64
}

/// Resolve the thumbnails of the chosen covers, without joining an entire
/// geotagged collection or loading full asset details for the album grid.
pub(super) fn fill_cover_versions<'a>(
    conn: &Connection,
    scope: &RbacScope,
    mut covers: impl Iterator<Item = (&'a str, &'a mut Option<i64>)>,
) -> DbResult<()> {
    let mut params = vec![Value::Null];
    let visible = rbac_sql::folder_clause("a", scope, &mut params);
    let sql = format!(
        "SELECT picked.key, a.thumb_rel_path
         FROM json_each(?1) AS picked
         CROSS JOIN assets a ON a.id = picked.value
         WHERE a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {visible}
           AND a.thumb_ready = 1 AND a.thumb_rel_path <> ''"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut batch = Vec::new();
    loop {
        batch.clear();
        batch.extend(covers.by_ref().take(512));
        if batch.is_empty() {
            return Ok(());
        }
        let ids: Vec<_> = batch.iter().map(|&(id, _)| id).collect();
        params[0] = Value::Text(serde_json::to_string(&ids)?);
        let mut rows = stmt.query(params_from_iter(&params))?;
        while let Some(row) = rows.next()? {
            let index = usize::from(row.get::<_, u16>(0)?);
            let path = row.get::<_, String>(1)?;
            *batch[index].1 = Some(thumb_version(&path));
        }
    }
}

const LAYOUT_HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// A replaced photo can keep its id while changing its thumbnail.
fn layout_item_hash(mut value: u64, id: &str, version: i64) -> u64 {
    for b in id
        .bytes()
        .chain(std::iter::once(b'\n'))
        .chain(version.to_le_bytes())
    {
        value ^= u64::from(b);
        value = value.wrapping_mul(0x0100_0000_01b3);
    }
    value
}

/// FNV-1a fingerprint of an ordered id list, so separately loaded per-tile data can be checked
/// against the layout it belongs to.
pub fn ids_fingerprint(ids: &[String]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for id in ids {
        for b in id.bytes().chain(std::iter::once(b'\n')) {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// ThumbHash placeholders (base64) of every tile of the layout for `query`, in layout order,
/// with the layout's id fingerprint.
pub fn list_timeline_placeholders(
    conn: &Connection,
    scope: &RbacScope,
    query: &AssetListQuery,
) -> DbResult<(String, Vec<Option<String>>)> {
    let Some((params, where_sql)) = build_asset_list_filter(scope, query)? else {
        return Ok((format!("{LAYOUT_HASH_SEED:016x}"), Vec::new()));
    };
    let sql = format!(
        "SELECT a.id, a.thumbhash, a.thumb_rel_path
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
         ORDER BY a.capture_at_ms DESC, a.id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut fingerprint = LAYOUT_HASH_SEED;
    let mut hashes = Vec::new();
    let mut rows = stmt.query(params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        let version = thumb_version(row.get::<_, Option<String>>(2)?.as_deref().unwrap_or(""));
        fingerprint = layout_item_hash(fingerprint, &row.get::<_, String>(0)?, version);
        let hash: Option<Vec<u8>> = row.get(1)?;
        hashes.push(
            hash.filter(|h| !h.is_empty())
                .map(|h| base64::engine::general_purpose::STANDARD_NO_PAD.encode(h)),
        );
    }
    Ok((format!("{fingerprint:016x}"), hashes))
}

/// Per-thumbnail statistics stored on `assets` (placeholder colour/ThumbHash and sharpness).
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbStatsRow {
    pub avg_rgb: u32,
    pub thumbhash: Vec<u8>,
    pub sharpness: f32,
}

/// Commit the placeholder and the image together. The decoder may have
/// started before a rescan or another member of the same stack was adopted.
pub fn record_generated_thumb(
    conn: &Connection,
    source: &AssetFileView,
    previous_thumb: Option<&str>,
    rel_path: &str,
    stats: &ThumbStatsRow,
    dhash64: i64,
) -> DbResult<()> {
    let recorded = conn.execute(
        "UPDATE assets
         SET thumb_rel_path=?1, thumb_ready=1, updated_at_ms=?2,
             avg_rgb=?3, thumbhash=?4, sharpness=?5, dhash64=?12
         WHERE id=?6 AND thumb_rel_path IS ?7
           AND EXISTS (SELECT 1 FROM asset_files
                       WHERE asset_id=?6 AND id=?8 AND is_missing=0 AND partial_blake3=?9
                         AND content_blake3 IS ?10 AND mtime_ms=?11)",
        params![
            rel_path,
            now_ms(),
            i64::from(stats.avg_rgb),
            stats.thumbhash,
            f64::from(stats.sharpness),
            source.asset_id,
            previous_thumb,
            source.id,
            source.partial_blake3,
            source.content_blake3,
            source.mtime_ms,
            dhash64,
        ],
    )?;
    if recorded == 0 {
        return Err(DbError::NotFound(
            "Photo changed during thumbnail generation.".into(),
        ));
    }
    Ok(())
}

/// Stores the statistics of `thumb_rel_path` only if it is still `asset_id`'s thumbnail.
pub fn set_asset_thumb_stats_for_thumb(
    conn: &Connection,
    asset_id: &str,
    stats: &ThumbStatsRow,
    thumb_rel_path: &str,
) -> DbResult<bool> {
    let count = conn
        .prepare_cached(
            "UPDATE assets SET avg_rgb = ?1, thumbhash = ?2, sharpness = ?3
         WHERE id = ?4 AND thumb_rel_path = ?5",
        )?
        .execute(params![
            i64::from(stats.avg_rgb),
            stats.thumbhash,
            f64::from(stats.sharpness),
            asset_id,
            thumb_rel_path
        ])?;
    Ok(count != 0)
}

/// Score an existing thumbnail without rewriting its colour or placeholder.
/// If the photo or thumbnail changed while we decoded it, leave it for a later pass.
pub fn fill_sharpness(
    conn: &Connection,
    asset_id: &str,
    thumb_rel_path: &str,
    score: f32,
) -> DbResult<()> {
    conn.execute(
        "UPDATE assets SET sharpness=?1
        WHERE id=?2 AND thumb_rel_path=?3 AND sharpness IS NULL AND thumb_ready=1
          AND deleted_at_ms IS NULL AND is_hidden=0",
        params![f64::from(score), asset_id, thumb_rel_path],
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum ThumbnailTask {
    Generate,
    Statistics,
}

pub struct ThumbnailCandidate {
    pub id: String,
    pub capture_at_ms: i64,
    pub thumb_rel_path: Option<String>,
    pub needs_placeholder: bool,
}

/// Page through the active capture index once. Failed or offline items left in
/// place must not force a progressively larger read of all previous pages.
pub fn pending_thumbnails(
    conn: &Connection,
    task: ThumbnailTask,
    after: Option<&(i64, String)>,
    limit: usize,
) -> DbResult<Vec<ThumbnailCandidate>> {
    let (join, filter) = match task {
        ThumbnailTask::Statistics => (
            "",
            "a.thumb_ready=1 AND a.thumb_rel_path IS NOT NULL
            AND (a.avg_rgb IS NULL OR a.thumbhash IS NULL OR a.sharpness IS NULL)",
        ),
        ThumbnailTask::Generate => (
            "JOIN folders f ON f.id=a.folder_id",
            "(a.thumb_ready=0 OR a.thumb_rel_path IS NULL) AND f.is_offline=0
             AND EXISTS(SELECT 1 FROM asset_files af WHERE af.asset_id=a.id AND af.is_missing=0)",
        ),
    };
    let mut args = vec![rusqlite::types::Value::Integer(limit.min(1024) as i64)];
    let cursor = match after {
        None => "",
        Some((stamp, id)) => {
            args.push((*stamp).into());
            args.push(id.clone().into());
            "AND (a.capture_at_ms, a.id) < (?2, ?3)"
        }
    };
    let sql=format!("SELECT a.id,a.capture_at_ms,a.thumb_rel_path,a.avg_rgb IS NULL OR a.thumbhash IS NULL FROM assets a {join}
         WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0 AND {filter} {cursor}
         ORDER BY a.capture_at_ms DESC, a.id DESC LIMIT ?1");
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        Ok(ThumbnailCandidate {
            id: row.get(0)?,
            capture_at_ms: row.get(1)?,
            thumb_rel_path: row.get(2)?,
            needs_placeholder: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Returns year/month asset count buckets ordered newest-first, scoped by `scope`.
pub fn list_timeline_buckets(
    conn: &Connection,
    scope: &RbacScope,
) -> DbResult<Vec<TimelineBucket>> {
    list_timeline_buckets_filtered(conn, scope, None, None, true)
}

/// Returns year/month asset count buckets filtered by optional folder, nested subfolder prefix,
/// and stack-collapse setting.
pub fn list_timeline_buckets_filtered(
    conn: &Connection,
    scope: &RbacScope,
    folder_id: Option<&str>,
    path_prefix: Option<&str>,
    collapse_stacks: bool,
) -> DbResult<Vec<TimelineBucket>> {
    if let Some(fid) = folder_id {
        if !scope.allows_folder(fid) {
            return Ok(Vec::new());
        }
    }
    let path_prefix_norm = match path_prefix {
        Some(raw) => crate::repo::stacks::normalize_subfolder_prefix(raw)?,
        None => None,
    };
    let path_prefix_like = path_prefix_norm.as_deref().map(escape_like_prefix);

    let mut params: Vec<Value> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    append_scope_clauses(
        "a",
        scope,
        folder_id,
        path_prefix_like.as_deref(),
        None,
        &mut params,
        &mut clauses,
    );
    if collapse_stacks {
        append_stack_collapse_clause(
            scope,
            folder_id,
            path_prefix_like.as_deref(),
            None,
            Vec::new(),
            &mut params,
            &mut clauses,
        );
    }
    let where_sql = clauses.join(" AND ");
    let sql = format!(
        "SELECT a.capture_at_ms
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;

    let mut counts: HashMap<(i32, u32), u64> = HashMap::new();
    let mut cur_ym: Option<((i32, u32), u64)> = None;

    while let Some(row) = rows.next()? {
        let ms: i64 = row.get(0)?;
        let ym = year_month_from_unix_ms(ms);
        match &mut cur_ym {
            Some((active_ym, run_count)) if *active_ym == ym => {
                *run_count += 1;
            }
            Some((active_ym, run_count)) => {
                *counts.entry(*active_ym).or_insert(0) += *run_count;
                *active_ym = ym;
                *run_count = 1;
            }
            None => {
                cur_ym = Some((ym, 1));
            }
        }
    }
    if let Some((active_ym, run_count)) = cur_ym {
        *counts.entry(active_ym).or_insert(0) += run_count;
    }

    let mut buckets: Vec<TimelineBucket> = counts
        .into_iter()
        .map(|((year, month), count)| TimelineBucket { year, month, count })
        .collect();
    buckets.sort_unstable_by(|a, b| b.year.cmp(&a.year).then_with(|| b.month.cmp(&a.month)));

    Ok(buckets)
}

/// Only the fields needed to draw Trash and confirm how a purge will treat each original.
#[derive(Debug, serde::Serialize)]
pub struct TrashPreview {
    pub id: String,
    pub folder_id: String,
    pub title: Option<String>,
    pub capture_at_ms: i64,
    pub deleted_at_ms: i64,
    pub allow_disk_delete: bool,
    pub purge_pending: bool,
    pub rescan_required: bool,
}

pub fn trash_previews(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<TrashPreview>> {
    let mut params = Vec::new();
    let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
    let mut stmt = conn.prepare(&format!(
        "SELECT v.id, v.folder_id, v.effective_title, v.effective_capture_at_ms,
                v.deleted_at_ms, f.allow_disk_delete, a.purge_claim,
                EXISTS(SELECT 1 FROM asset_files af WHERE af.asset_id=a.id AND af.rescan_required=1)
         FROM v_assets_effective v
         JOIN assets a ON a.id=v.id
         JOIN folders f ON f.id=v.folder_id
         WHERE v.deleted_at_ms IS NOT NULL AND {rbac_clause}
         ORDER BY v.deleted_at_ms DESC, v.id DESC"
    ))?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok(TrashPreview {
            id: row.get(0)?,
            folder_id: row.get(1)?,
            title: row.get(2)?,
            capture_at_ms: row.get(3)?,
            deleted_at_ms: row.get(4)?,
            allow_disk_delete: row.get(5)?,
            purge_pending: row.get::<_, i64>(6)? != 0,
            rescan_required: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Lists soft-deleted assets visible under `scope`, ordered by deletion time descending.
pub fn list_trash(conn: &Connection, scope: &RbacScope) -> DbResult<(Vec<AssetSummary>, i64)> {
    let mut params: Vec<Value> = Vec::new();
    let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
    let sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS}
         FROM v_assets_effective v
         WHERE v.deleted_at_ms IS NOT NULL
           AND {rbac_clause}
         ORDER BY v.deleted_at_ms DESC, v.id DESC"
    );

    let mut stmt = conn.prepare(&sql)?;
    let items = stmt
        .query_map(params_from_iter(params), row_to_asset_summary)?
        .collect::<Result<Vec<_>, _>>()?;
    let total_count = items.len() as i64;
    Ok((items, total_count))
}

/// Counts active (non-deleted, non-hidden) assets visible under `scope`.
pub fn count_active_assets(conn: &Connection, scope: &RbacScope) -> DbResult<u64> {
    let count = count_by_facets(conn, scope, None, None, false)?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Loads full asset inspection metadata (`AssetDetail`) if visible under `scope`.
pub fn get_asset_detail(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
) -> DbResult<Option<AssetDetail>> {
    get_asset_detail_for_user(conn, scope, asset_id, None)
}

/// Fetches full asset detail scoped by `scope`, filtering `album_ids` to albums accessible by `caller`.
pub fn get_asset_detail_for_user(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    caller: Option<(&str, truongphoto_core::Role)>,
) -> DbResult<Option<AssetDetail>> {
    // An editor can replace the file while the inspector fetches side
    // metadata. Keep the versioned playback URLs on the same snapshot.
    let _snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let mut params: Vec<Value> = vec![Value::Text(asset_id.to_string())];
    let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
    let trash_clause = if matches!(caller, Some((_, truongphoto_core::Role::Viewer))) {
        "AND v.deleted_at_ms IS NULL"
    } else {
        ""
    };
    let sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS}
         FROM v_assets_effective v
         WHERE v.id = ?1
           AND v.is_hidden = 0
           {trash_clause}
           AND {rbac_clause}
         LIMIT 1"
    );

    let Some(summary) = conn
        .query_row(&sql, params_from_iter(params), row_to_asset_summary)
        .optional()?
    else {
        return Ok(None);
    };

    let stack_members =
        crate::repo::stacks::load_stack_members(conn, scope, summary.stack_group_id.as_deref())?;
    let mut summary_slice = [summary];
    crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut summary_slice)?;
    let [summary] = summary_slice;

    let files = load_asset_files(conn, asset_id)?;
    let photo_meta = load_photo_meta(conn, asset_id)?;
    let video_meta = load_video_meta(conn, asset_id)?;
    let overrides = load_user_overrides(conn, asset_id)?;
    let tags = tags::list_active_tags(conn, asset_id)?;

    let album_ids = match caller {
        Some((user_id, role)) if role != truongphoto_core::Role::Admin => {
            let mut album_stmt = conn.prepare(
                "SELECT aa.album_id
                 FROM album_assets aa
                 JOIN albums al ON al.id = aa.album_id
                 WHERE aa.asset_id = ?1
                   AND (
                       al.owner_user_id = ?2
                       OR EXISTS (
                           SELECT 1 FROM album_shares s
                           WHERE s.album_id = al.id AND s.shared_with_user_id = ?2
                       )
                   )
                 ORDER BY aa.added_at_ms ASC, aa.album_id ASC",
            )?;
            let ids = album_stmt
                .query_map(params![asset_id, user_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        }
        _ => {
            let mut album_stmt = conn.prepare(
                "SELECT album_id
                 FROM album_assets
                 WHERE asset_id = ?1
                 ORDER BY added_at_ms ASC, album_id ASC",
            )?;
            let ids = album_stmt
                .query_map(params![asset_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        }
    };

    let mut playback = build_playback_info(asset_id, summary.kind, &files, video_meta.as_ref());
    let revision = crate::repo::ingest::media_revision(conn, asset_id)?;
    let temporary_raw = summary.kind.temporary_raw(&files).is_some();
    if revision > 0 || temporary_raw {
        // Browsers also reuse decoded images already held by a viewer.
        // Change the URL on edits even when the original name is unchanged.
        let suffix = format!("?rev={revision}");
        playback.preview_url.push_str(&suffix);
        if temporary_raw {
            playback.preview_url.push_str("&source=temporary-raw");
        }
        playback.original_url.push_str(&suffix);
        for url in [
            &mut playback.direct_url,
            &mut playback.live_video_url,
            &mut playback.hls_url,
        ]
        .into_iter()
        .flatten()
        {
            url.push_str(&suffix);
        }
    }
    if let Some(version) = summary.thumb_v {
        playback.thumb_url.push_str(&format!("?v={version}"));
    }

    Ok(Some(AssetDetail {
        summary,
        files,
        photo_meta,
        video_meta,
        overrides,
        tags,
        // Computed from the thumbnail by the detail endpoint when asked for.
        histogram: None,
        album_ids,
        playback,
        stack_members,
    }))
}

/// Tuple returned by [`get_asset_with_files`] for `/api/media/{id}/*` handlers.
pub type AssetWithFiles = (
    AssetSummary,
    Vec<AssetFileView>,
    FolderRecord,
    Option<VideoMetaView>,
);

/// A physical file to copy. No thumbnails, metadata or video probes are
/// needed when exporting a large selection of originals.
#[derive(Debug)]
pub struct ExportSource {
    pub root: String,
    pub relative: String,
    pub unavailable: bool,
}

/// Keep an entry for every selected item, including selections that went
/// stale while the folder picker was open. A missing file must still count.
pub fn export_sources(
    conn: &Connection,
    scope: &RbacScope,
    ids: &[String],
    include_raw: bool,
) -> DbResult<Vec<Vec<ExportSource>>> {
    let mut values = vec![
        Value::Text(serde_json::to_string(ids)?),
        Value::Integer(bool_to_int(include_raw)),
    ];
    let visible = rbac_sql::folder_clause("a", scope, &mut values);
    let sql = format!(
        "SELECT picked.key, folder.root_path, file.rel_path, folder.is_offline OR file.is_missing
         FROM json_each(?1) AS picked
         CROSS JOIN assets a ON a.id = picked.value
         JOIN folders folder ON folder.id = a.folder_id
         JOIN asset_files file ON file.asset_id = a.id AND file.folder_id = a.folder_id
         WHERE a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {visible}
           AND (file.file_role IN ('primary','jpeg_companion','live_video')
                OR (?2 AND file.file_role = 'raw'))
         ORDER BY picked.key, (file.file_role = 'primary') DESC, file.file_role, file.rel_path"
    );
    let mut groups: Vec<_> = (0..ids.len()).map(|_| Vec::new()).collect();
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    while let Some(row) = rows.next()? {
        let index = row.get::<_, u32>(0)? as usize;
        groups[index].push(ExportSource {
            root: row.get(1)?,
            relative: row.get(2)?,
            unavailable: row.get(3)?,
        });
    }
    Ok(groups)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ThumbnailLocation {
    pub rel_path: Option<String>,
    pub directory: Option<String>,
}

/// The scrolling path does not need the folder record, source files, video
/// metadata, EXIF overrides or full app configuration. Keep the visibility
/// checks identical to `get_asset_with_files_filtered`, including Trash.
pub fn thumbnail_location(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    include_trashed: bool,
) -> DbResult<Option<ThumbnailLocation>> {
    cached_location(
        conn,
        scope,
        asset_id,
        include_trashed,
        "a.thumb_rel_path, json_extract(s.value_json, '$.thumbnails_dir')",
        |row| {
            Ok(ThumbnailLocation {
                rel_path: row.get(0)?,
                directory: row.get(1)?,
            })
        },
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct StreamLocation {
    pub revision: i64,
    pub directory: Option<String>,
}

/// A player can make hundreds of requests for one video. Once the
/// playlist exists we only need permission, the cache path and revision.
pub fn stream_location(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    include_trashed: bool,
) -> DbResult<Option<StreamLocation>> {
    cached_location(
        conn,
        scope,
        asset_id,
        include_trashed,
        "a.media_revision, json_extract(s.value_json, '$.cache_dir')",
        |row| {
            Ok(StreamLocation {
                revision: row.get(0)?,
                directory: row.get(1)?,
            })
        },
    )
}

fn cached_location<T>(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    include_trashed: bool,
    columns: &'static str,
    decode: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> DbResult<Option<T>> {
    let mut values = vec![
        Value::Text(asset_id.to_owned()),
        Value::Integer(bool_to_int(include_trashed)),
    ];
    let allowed = rbac_sql::folder_clause("a", scope, &mut values);
    let sql = format!(
        "SELECT {columns}
         FROM assets a
         JOIN folders f ON f.id = a.folder_id
         LEFT JOIN settings s ON s.key = 'app_settings'
         WHERE a.id=?1 AND a.is_hidden=0 AND (?2 OR a.deleted_at_ms IS NULL) AND {allowed}"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    Ok(stmt
        .query_row(params_from_iter(values), decode)
        .optional()?)
}

/// Fast projection for media streaming handlers (`/api/media/{id}/*`) scoped by `scope`.
///
/// Excludes soft-deleted (trashed) assets by default.
pub fn get_asset_with_files(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
) -> DbResult<Option<AssetWithFiles>> {
    get_asset_with_files_filtered(conn, scope, asset_id, false)
}

/// Fast projection for media streaming handlers (`/api/media/{id}/*`) with explicit trash visibility.
pub fn get_asset_with_files_filtered(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    include_trashed: bool,
) -> DbResult<Option<AssetWithFiles>> {
    let mut params: Vec<Value> = vec![Value::Text(asset_id.to_string())];
    let rbac_clause = rbac_sql::folder_clause("v", scope, &mut params);
    let trash_clause = if include_trashed {
        ""
    } else {
        "AND v.deleted_at_ms IS NULL"
    };
    let sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS}
         FROM v_assets_effective v
         WHERE v.id = ?1
           AND v.is_hidden = 0
           {trash_clause}
           AND {rbac_clause}
         LIMIT 1"
    );

    let Some(summary) = conn
        .prepare_cached(&sql)?
        .query_row(params_from_iter(params), row_to_asset_summary)
        .optional()?
    else {
        return Ok(None);
    };

    let Some(folder) = folders::get_folder_by_id(conn, &summary.folder_id)? else {
        return Ok(None);
    };
    let files = load_asset_files(conn, asset_id)?;
    let video_meta = load_video_meta(conn, asset_id)?;
    Ok(Some((summary, files, folder, video_meta)))
}

/// Sets `assets.is_favorite` for an asset visible under `scope`.
///
/// Returns `Ok(None)` if the asset does not exist, is hidden, or is outside `scope`.
pub fn set_asset_favorite(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    is_favorite: bool,
) -> DbResult<Option<bool>> {
    let mut params: Vec<Value> = vec![
        Value::Integer(bool_to_int(is_favorite)),
        Value::Integer(now_ms()),
        Value::Text(asset_id.to_string()),
    ];
    let rbac_clause = rbac_sql::folder_clause("assets", scope, &mut params);
    let sql = format!(
        "UPDATE assets
         SET is_favorite = ?1, updated_at_ms = ?2
         WHERE id = ?3 AND is_hidden = 0 AND deleted_at_ms IS NULL AND {rbac_clause}"
    );
    let affected = conn.execute(&sql, params_from_iter(params))?;
    if affected == 0 {
        Ok(None)
    } else {
        Ok(Some(is_favorite))
    }
}

/// Re-read the recipient's access and the affected stars in a single snapshot.
/// Drive the lookup from the changed IDs, even if the library has millions of
/// favorites. Exclude edits superseded before delivery to a slower device.
pub fn visible_favorite_changes(
    conn: &Connection,
    user_id: &str,
    asset_ids: &[String],
    favorite: bool,
) -> DbResult<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id
         FROM users u
         CROSS JOIN json_each(?2) changed
         CROSS JOIN assets a ON a.id=changed.value
         WHERE u.id=?1 AND u.disabled_at_ms IS NULL
           AND a.is_hidden=0 AND a.deleted_at_ms IS NULL AND a.is_favorite=?3
           AND (u.role='admin' OR EXISTS (
               SELECT 1 FROM user_folder_acls acl WHERE acl.user_id=u.id AND acl.folder_id=a.folder_id
           ))
         ORDER BY changed.key",
    )?;
    let rows = stmt.query_map(
        params![user_id, serde_json::to_string(asset_ids)?, favorite],
        |row| row.get(0),
    )?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Confirm all active, visible photos that now have the requested state, including
/// ones that were already set. A failed chunk rolls back the entire request.
pub fn set_assets_favorite(
    conn: &Connection,
    scope: &RbacScope,
    asset_ids: &[String],
    is_favorite: bool,
) -> DbResult<Vec<String>> {
    if asset_ids.is_empty() {
        return Ok(Vec::new());
    }
    with_savepoint(conn, "set_assets_favorite", || {
        let timestamp = now_ms();
        let mut confirmed = HashSet::with_capacity(asset_ids.len());
        for chunk in asset_ids.chunks(BATCH_IN_CHUNK) {
            let mut params = vec![
                Value::Integer(bool_to_int(is_favorite)),
                Value::Integer(timestamp),
            ];
            let Some(id_list) = push_unique_id_placeholders(chunk, &mut params) else {
                continue;
            };
            let rbac_clause = rbac_sql::folder_clause("assets", scope, &mut params);
            let sql = format!(
                "UPDATE assets
                 SET is_favorite = ?1,
                     updated_at_ms = CASE WHEN is_favorite = ?1 THEN updated_at_ms ELSE ?2 END
                 WHERE id IN ({id_list}) AND is_hidden = 0 AND deleted_at_ms IS NULL
                   AND {rbac_clause} RETURNING id"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(params_from_iter(params), |r| r.get::<_, String>(0))? {
                confirmed.insert(row?);
            }
        }
        // Preserve selection order and report each photo once, even across chunks.
        Ok(asset_ids
            .iter()
            .filter(|id| confirmed.remove(id.as_str()))
            .cloned()
            .collect())
    })
}

/// Non-destructively merges partial user overrides into `user_overrides` and updates `assets.updated_at_ms`.
///
/// Returns `Ok(None)` if the asset does not exist, is hidden, or is outside `scope`.
pub fn upsert_user_overrides(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
    actor_user_id: &str,
    req: &UpdateOverridesRequest,
) -> DbResult<Option<()>> {
    if let Some(rating) = req.rating {
        if rating > 5 {
            return Err(DbError::InvalidArgument(
                "rating must be between 0 and 5".to_string(),
            ));
        }
    }

    let mut check_params: Vec<Value> = vec![Value::Text(asset_id.to_string())];
    let rbac_clause = rbac_sql::folder_clause("a", scope, &mut check_params);
    let check_sql = format!(
        "SELECT 1 FROM assets a WHERE a.id = ?1 AND a.is_hidden = 0 AND a.deleted_at_ms IS NULL AND {rbac_clause} LIMIT 1"
    );
    let exists: Option<i64> = conn
        .query_row(&check_sql, params_from_iter(check_params), |row| row.get(0))
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }

    let existing = load_user_overrides(conn, asset_id)?.unwrap_or_default();
    let cleared = |field: &str| req.clear.iter().any(|c| c == field);
    // A field named in `clear` goes back to the photo's own value; otherwise a sent value
    // replaces the current override and a missing one keeps it.
    fn pick<T>(clear: bool, sent: Option<T>, current: Option<T>) -> Option<T> {
        if clear {
            None
        } else {
            sent.or(current)
        }
    }
    let merged_title = pick(cleared("title"), req.title.clone(), existing.title);
    let merged_description = pick(
        cleared("description"),
        req.description.clone(),
        existing.description,
    );
    let merged_capture_at_ms = pick(
        cleared("capture_at_ms"),
        req.capture_at_ms,
        existing.capture_at_ms,
    );
    let merged_gps_lat = pick(cleared("gps"), req.gps_lat, existing.gps_lat);
    let merged_gps_lon = pick(cleared("gps"), req.gps_lon, existing.gps_lon);
    let merged_geo_city = pick(cleared("geo_city"), req.geo_city.clone(), existing.geo_city);
    let merged_geo_admin1 = pick(
        cleared("geo_admin1"),
        req.geo_admin1.clone(),
        existing.geo_admin1,
    );
    let merged_geo_country = pick(
        cleared("geo_country"),
        req.geo_country.clone(),
        existing.geo_country,
    );
    let merged_geo_country_code = pick(
        cleared("geo_country_code") || cleared("geo_country"),
        req.geo_country_code.clone(),
        existing.geo_country_code,
    );
    let merged_rating = pick(cleared("rating"), req.rating, existing.rating).map(i64::from);
    let ts = now_ms();

    with_savepoint(conn, "upsert_user_overrides", || {
        conn.execute(
            "INSERT INTO user_overrides (
                asset_id, title, description, capture_at_ms, gps_lat, gps_lon,
                geo_city, geo_admin1, geo_country, geo_country_code,
                rating, updated_by, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(asset_id) DO UPDATE SET
                title = excluded.title,
                description = excluded.description,
                capture_at_ms = excluded.capture_at_ms,
                gps_lat = excluded.gps_lat,
                gps_lon = excluded.gps_lon,
                geo_city = excluded.geo_city,
                geo_admin1 = excluded.geo_admin1,
                geo_country = excluded.geo_country,
                geo_country_code = excluded.geo_country_code,
                rating = excluded.rating,
                updated_by = excluded.updated_by,
                updated_at_ms = excluded.updated_at_ms",
            params![
                asset_id,
                merged_title,
                merged_description,
                merged_capture_at_ms,
                merged_gps_lat,
                merged_gps_lon,
                merged_geo_city,
                merged_geo_admin1,
                merged_geo_country,
                merged_geo_country_code,
                merged_rating,
                actor_user_id,
                ts,
            ],
        )?;
        conn.execute(
            "UPDATE assets
             SET capture_at_ms = COALESCE(
                     (SELECT o.capture_at_ms FROM user_overrides o WHERE o.asset_id = assets.id),
                     (SELECT p.taken_at_ms FROM deterministic_photo_meta p WHERE p.asset_id = assets.id),
                     (SELECT v.taken_at_ms FROM deterministic_video_meta v WHERE v.asset_id = assets.id),
                     -- No camera date: the file's own time, as at import (the column itself
                     -- may still hold an edited date being reset).
                     (SELECT af.mtime_ms FROM asset_files af WHERE af.id = assets.primary_file_id),
                     assets.capture_at_ms
                 ),
                 updated_at_ms = ?1
             WHERE id = ?2",
            params![ts, asset_id],
        )?;
        crate::repo::map::sync_asset_geo(conn, asset_id)?;
        Ok(())
    })?;

    Ok(Some(()))
}

fn push_unique_id_placeholders(ids: &[String], params: &mut Vec<Value>) -> Option<String> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut placeholders = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.as_str()) {
            let idx = params.len() + 1;
            params.push(Value::Text(id.clone()));
            placeholders.push(format!("?{idx}"));
        }
    }
    if placeholders.is_empty() {
        None
    } else {
        Some(placeholders.join(", "))
    }
}

const BATCH_IN_CHUNK: usize = 400;

/// Soft-deletes non-deleted, non-hidden assets in `asset_ids` scoped by `scope`.
pub fn soft_delete_assets(
    conn: &Connection,
    scope: &RbacScope,
    actor_user_id: &str,
    asset_ids: &[String],
    now_ms: i64,
) -> DbResult<usize> {
    Ok(soft_delete_with_receipt(conn, scope, actor_user_id, asset_ids, now_ms)?.len())
}

/// Return only the IDs this operation changed, including expanded stack members.
pub fn soft_delete_with_receipt(
    conn: &Connection,
    scope: &RbacScope,
    actor_user_id: &str,
    asset_ids: &[String],
    now_ms: i64,
) -> DbResult<Vec<String>> {
    if asset_ids.is_empty() {
        return Ok(Vec::new());
    }

    with_savepoint(conn, "soft_delete_assets", || {
        let mut updated = Vec::new();
        for chunk in asset_ids.chunks(BATCH_IN_CHUNK) {
            let mut params: Vec<Value> = vec![
                Value::Integer(now_ms),
                Value::Text(actor_user_id.to_string()),
            ];
            let Some(id_list) = push_unique_id_placeholders(chunk, &mut params) else {
                continue;
            };
            let rbac_clause = rbac_sql::folder_clause("assets", scope, &mut params);
            let sql = format!(
                "UPDATE assets
                 SET deleted_at_ms = ?1, deleted_by = ?2, updated_at_ms = ?1
                 WHERE id IN ({id_list})
                   AND deleted_at_ms IS NULL
                   AND is_hidden = 0
                   AND {rbac_clause} RETURNING id"
            );
            let affected = conn
                .prepare(&sql)?
                .query_map(params_from_iter(params), |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if !affected.is_empty() {
                crate::repo::map::sync_assets_geo(conn, chunk)?;
                updated.extend(affected);
            }
        }
        Ok(updated)
    })
}

/// Recheck the exact trash event, folder policy and recorded files in the
/// writer. A restore followed by a new delete is a different trash event.
pub fn still_purgeable(conn: &Connection, selected: &PurgeCandidate) -> DbResult<bool> {
    if selected.is_offline
        || !(selected.purge_claim == 0 || (selected.purge_claim == 2 && selected.allow_disk_delete))
    {
        return Ok(false);
    }
    let current = get_assets_for_purge(conn, Some(std::slice::from_ref(&selected.asset_id)))?;
    Ok(current.first() == Some(selected))
}

/// 0 is restorable, 1 is a legacy claim, 2 is possibly partly moved, and
/// 3 means disk operations may be in progress. If the app exits mid-move,
/// restart changes 3 to 2 so Restore cannot silently return a partial photo.
pub fn claim_for_file_move(conn: &Connection, selected: &PurgeCandidate) -> DbResult<bool> {
    with_savepoint(conn, "claim_disk_purge", || {
        if !selected.allow_disk_delete || !still_purgeable(conn, selected)? {
            return Ok(false);
        }
        Ok(conn.execute(
            "UPDATE assets SET purge_claim=3 WHERE id=?1 AND purge_claim IN (0,2)",
            [&selected.asset_id],
        )? == 1)
    })
}

/// A later Empty Trash may finish a partly moved asset.
pub fn mark_purge_partial(conn: &Connection, asset_id: &str) -> DbResult<()> {
    conn.execute(
        "UPDATE assets SET purge_claim = 2 WHERE id = ?1",
        params![asset_id],
    )?;
    Ok(())
}

/// Return a previously complete photo to Trash only when no files moved.
pub fn release_purge_claim(conn: &Connection, asset_id: &str) -> DbResult<()> {
    conn.execute(
        "UPDATE assets SET purge_claim = 0 WHERE id = ?1 AND purge_claim IN (1,3)",
        params![asset_id],
    )?;
    Ok(())
}

/// Clears purge claims left by a purge interrupted by a crash or shutdown.
pub fn clear_stale_purge_claims(conn: &Connection) -> DbResult<usize> {
    Ok(conn.execute(
        "UPDATE assets SET purge_claim = CASE purge_claim WHEN 3 THEN 2 ELSE 0 END
         WHERE purge_claim IN (1, 3)",
        [],
    )?)
}

/// Collect only ambiguous external edits from the exact restoration set.
/// The scanner checks these files again after the write transaction ends.
pub fn restore_with_rescans(
    conn: &Connection,
    scope: &RbacScope,
    asset_ids: &[String],
    now_ms: i64,
) -> DbResult<(usize, HashMap<String, Vec<String>>)> {
    with_savepoint(conn, "restore_with_rescans", || {
        let mut values = vec![Value::Text(serde_json::to_string(asset_ids)?)];
        let allowed = rbac_sql::folder_clause("a", scope, &mut values);
        let sql = format!(
            "SELECT af.folder_id,af.rel_path
             FROM assets a JOIN asset_files af ON af.asset_id=a.id
             WHERE a.id IN (SELECT value FROM json_each(?1))
               AND a.deleted_at_ms IS NOT NULL AND a.purge_claim=0
               AND af.rescan_required=1 AND {allowed}"
        );
        let mut paths: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(params_from_iter(values))?;
            while let Some(row) = rows.next()? {
                paths.entry(row.get(0)?).or_default().push(row.get(1)?);
            }
        }
        let count = restore_assets(conn, scope, asset_ids, now_ms)?;
        Ok((count, paths))
    })
}

/// Restores soft-deleted assets in `asset_ids` back to the library, scoped by `scope`.
pub fn restore_assets(
    conn: &Connection,
    scope: &RbacScope,
    asset_ids: &[String],
    now_ms: i64,
) -> DbResult<usize> {
    if asset_ids.is_empty() {
        return Ok(0);
    }

    with_savepoint(conn, "restore_assets", || {
        let mut total_affected = 0usize;
        for chunk in asset_ids.chunks(BATCH_IN_CHUNK) {
            let mut params: Vec<Value> = vec![Value::Integer(now_ms)];
            let Some(id_list) = push_unique_id_placeholders(chunk, &mut params) else {
                continue;
            };
            let rbac_clause = rbac_sql::folder_clause("assets", scope, &mut params);
            let sql = format!(
                "UPDATE assets
                 SET deleted_at_ms = NULL, deleted_by = NULL, updated_at_ms = ?1
                 WHERE id IN ({id_list})
                   AND deleted_at_ms IS NOT NULL
                   AND purge_claim = 0
                   AND {rbac_clause}"
            );
            let affected = conn.execute(&sql, params_from_iter(params))?;
            if affected > 0 {
                crate::repo::map::sync_assets_geo(conn, chunk)?;
                total_affected += affected;
            }
        }
        Ok(total_affected)
    })
}

/// Lists IDs of trashed assets whose `deleted_at_ms` is at or before `cutoff_ms`.
pub fn list_expired_trash(conn: &Connection, cutoff_ms: i64) -> DbResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id
         FROM assets
         WHERE deleted_at_ms IS NOT NULL
           AND deleted_at_ms <= ?1
         ORDER BY deleted_at_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![cutoff_ms], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Resolves trashed assets and their physical file records for permanent purge.
///
/// When `asset_ids` is `None`, selects all trashed assets across the library.
pub fn get_assets_for_purge(
    conn: &Connection,
    asset_ids: Option<&[String]>,
) -> DbResult<Vec<PurgeCandidate>> {
    let mut candidates = purge_headers(conn, asset_ids, i64::MAX)?;
    load_purge_files(conn, &mut candidates)?;
    Ok(candidates)
}

/// Snapshot which trash events the caller chose. Defer loading the larger
/// multi-file records until each batch is actually ready to be processed.
pub fn purge_headers(
    conn: &Connection,
    asset_ids: Option<&[String]>,
    cutoff_ms: i64,
) -> DbResult<Vec<PurgeCandidate>> {
    let selection = if asset_ids.is_some() {
        "AND a.id IN (SELECT value FROM json_each(?2))"
    } else {
        ""
    };
    let sql = format!(
        "SELECT a.id,a.folder_id,f.root_path,f.volume_uuid,f.allow_disk_delete,
                f.is_offline,a.thumb_rel_path,a.deleted_at_ms,a.purge_claim
         FROM assets a JOIN folders f ON f.id=a.folder_id
         WHERE a.deleted_at_ms IS NOT NULL AND a.deleted_at_ms <= ?1 {selection}
         ORDER BY a.deleted_at_ms,a.id"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut args = vec![Value::Integer(cutoff_ms)];
    if let Some(ids) = asset_ids {
        args.push(Value::Text(serde_json::to_string(ids)?));
    }
    let rows = stmt.query_map(params_from_iter(args), |row| {
        Ok(PurgeCandidate {
            asset_id: row.get(0)?,
            folder_id: row.get(1)?,
            folder_root_path: row.get(2)?,
            folder_volume_uuid: row.get(3)?,
            allow_disk_delete: row.get::<_, i64>(4)? != 0,
            is_offline: row.get::<_, i64>(5)? != 0,
            thumb_rel_path: row.get(6)?,
            deleted_at_ms: row.get(7)?,
            purge_claim: row.get(8)?,
            files: Vec::new(),
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn load_purge_files(conn: &Connection, candidates: &mut [PurgeCandidate]) -> DbResult<()> {
    let mut by_asset: HashMap<String, Vec<AssetFileView>> = HashMap::new();
    for chunk in candidates.chunks(BATCH_IN_CHUNK) {
        let mut file_params: Vec<Value> = Vec::with_capacity(chunk.len());
        let mut placeholders = Vec::with_capacity(chunk.len());
        for (idx, c) in chunk.iter().enumerate() {
            file_params.push(Value::Text(c.asset_id.clone()));
            placeholders.push(format!("?{}", idx + 1));
        }

        let files_sql = format!(
            "SELECT
                id, asset_id, folder_id, rel_path, file_role, mime_type, extension,
                file_size, mtime_ms, partial_blake3, content_identifier,
                embedded_video_offset, embedded_video_length, is_missing, content_blake3, rescan_required
             FROM asset_files
             WHERE asset_id IN ({})
             ORDER BY rel_path ASC, id ASC",
            placeholders.join(", ")
        );

        let mut file_stmt = conn.prepare_cached(&files_sql)?;
        let file_rows = file_stmt.query_map(params_from_iter(file_params), row_to_asset_file)?;
        for file in file_rows {
            let f = file?;
            by_asset.entry(f.asset_id.clone()).or_default().push(f);
        }
    }

    for candidate in candidates {
        candidate.files = by_asset.remove(&candidate.asset_id).unwrap_or_default();
    }

    Ok(())
}

/// Returns `true` if `asset_id` currently remains soft-deleted in Trash.
pub fn is_asset_trashed(conn: &Connection, asset_id: &str) -> DbResult<bool> {
    let trashed: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM assets WHERE id = ?1 AND deleted_at_ms IS NOT NULL LIMIT 1",
            params![asset_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(trashed.is_some())
}

/// Finalizes DB removal or hiding after a permanent purge.
///
/// Only mutates rows that are still soft-deleted (`deleted_at_ms IS NOT NULL`) so a concurrent
/// restore cannot be overwritten. Returns `true` if the row was purged.
pub fn delete_purged_asset_records(
    conn: &Connection,
    asset_id: &str,
    hide_only: bool,
) -> DbResult<bool> {
    if hide_only {
        let affected = with_savepoint(conn, "delete_purged_asset_records", || {
            let affected = conn.execute(
                "UPDATE assets
                 SET is_hidden = 1, deleted_at_ms = NULL, deleted_by = NULL, updated_at_ms = ?1
                 WHERE id = ?2 AND deleted_at_ms IS NOT NULL",
                params![now_ms(), asset_id],
            )?;
            if affected > 0 {
                crate::repo::map::sync_asset_geo(conn, asset_id)?;
            }
            Ok(affected)
        })?;
        Ok(affected > 0)
    } else {
        let affected = conn.execute(
            "DELETE FROM assets WHERE id = ?1 AND deleted_at_ms IS NOT NULL",
            params![asset_id],
        )?;
        Ok(affected > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_library() -> DbResult<Connection> {
        let mut conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        crate::migrations::run_migrations(&mut conn)?;
        conn.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
                VALUES ('f','Family','/f',1,1),('p','Personal','/p',1,1);
             INSERT INTO assets(id,folder_id,kind,is_favorite,stack_group_id,capture_at_ms,created_at_ms,updated_at_ms)
                VALUES ('a','f','photo',0,'stack',1,1,1),('b','f','photo',1,'stack',2,1,1),
                       ('c','p','photo',1,'stack',3,1,1),('d','f','video',0,NULL,3,1,1),
                       ('e','p','photo',1,NULL,3,1,1),('h','p','photo',0,'stack',4,1,1),
                       ('t','f','photo',1,NULL,5,1,1);
             UPDATE assets SET is_hidden=1 WHERE id='h';
             UPDATE assets SET deleted_at_ms=20 WHERE id='t';
             INSERT INTO deterministic_photo_meta(asset_id,camera_model,lens_model,gps_lat,gps_lon)
                VALUES ('c','Example','Lens',30.0,10.0);",
        )?;
        Ok(conn)
    }

    #[test]
    fn cover_versions_preserve_order_across_pages_and_skip_unavailable_photos() -> DbResult<()> {
        let db = sample_library()?;
        db.execute_batch(
            "UPDATE assets SET thumb_ready=1, thumb_rel_path=id || '.webp';
             UPDATE assets SET thumb_ready=0 WHERE id='b';
             UPDATE assets SET thumb_rel_path='' WHERE id='d';",
        )?;
        let ids = ["a", "b", "c", "missing", "t", "d", "a"];
        let mut versions = vec![None; 1027];
        fill_cover_versions(
            &db,
            &RbacScope::RestrictedFolders(vec!["f".into()]),
            ids.into_iter().cycle().zip(&mut versions),
        )?;
        for (id, version) in ids.into_iter().cycle().zip(versions) {
            assert_eq!(version, (id == "a").then(|| thumb_version("a.webp")));
        }
        let mut all = [None; 2];
        fill_cover_versions(
            &db,
            &RbacScope::AdminAll,
            ["h", "c"].into_iter().zip(&mut all),
        )?;
        assert_eq!(all, [None, Some(thumb_version("c.webp"))]);
        Ok(())
    }

    #[test]
    fn restore_only_refreshes_flagged_files_in_the_allowed_folders() -> DbResult<()> {
        let db = sample_library()?;
        db.execute_batch(
            "UPDATE assets SET deleted_at_ms=100 WHERE id IN ('a','b','c','e');
             UPDATE assets SET purge_claim=2 WHERE id='b';
             INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
             file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms,rescan_required)
             SELECT id,id,folder_id,id||'.jpg','primary','image/jpeg','jpg',200000,1,id,1,2,id!='e' FROM assets;"
        )?;
        let f = RbacScope::RestrictedFolders(vec!["f".into()]);
        let items = trash_previews(&db, &f)?;
        assert!(items
            .iter()
            .any(|x| x.id == "a" && x.rescan_required && !x.purge_pending));
        assert!(items.iter().all(|x| x.folder_id == "f"));
        let ids = ["a", "a", "b", "c", "d", "e"].map(String::from);
        let (count, files) = restore_with_rescans(&db, &f, &ids, 200)?;
        assert_eq!(count, 1);
        assert_eq!(files.len(), 1);
        assert_eq!(files["f"], ["a.jpg"]);
        let (count, files) = restore_with_rescans(&db, &RbacScope::AdminAll, &ids, 201)?;
        assert_eq!(count, 2);
        assert_eq!(files.len(), 1);
        assert_eq!(files["p"], ["c.jpg"]);
        assert!(restore_with_rescans(&db, &RbacScope::AdminAll, &ids, 202)?
            .1
            .is_empty());
        Ok(())
    }

    #[test]
    fn scrolling_and_decoding_apply_the_same_photo_visibility() -> DbResult<()> {
        let conn = sample_library()?;
        conn.execute(
            "UPDATE assets SET thumb_rel_path='a.webp',media_revision=7 WHERE id='a'",
            [],
        )?;
        assert_eq!(
            thumbnail_location(&conn, &RbacScope::AdminAll, "a", false)?
                .unwrap()
                .directory,
            None
        );
        crate::repo::settings::set_setting_json(
            &conn,
            crate::repo::settings::KEY_APP_SETTINGS,
            r#"{"thumbnails_dir":"/example/thumbs","cache_dir":"/example/cache"}"#,
        )?;
        for scope in [
            RbacScope::AdminAll,
            RbacScope::RestrictedFolders(vec!["f".into()]),
            RbacScope::RestrictedFolders(vec!["p".into()]),
            RbacScope::RestrictedFolders(vec![]),
        ] {
            for trash in [false, true] {
                for id in ["a", "b", "c", "e", "h", "t", "missing"] {
                    let brief = thumbnail_location(&conn, &scope, id, trash)?;
                    let full = get_asset_with_files_filtered(&conn, &scope, id, trash)?;
                    assert_eq!(
                        stream_location(&conn, &scope, id, trash)?,
                        full.as_ref().map(|_| StreamLocation {
                            revision: if id == "a" { 7 } else { 0 },
                            directory: Some("/example/cache".into()),
                        }),
                        "{scope:?} {id} trash={trash}"
                    );
                    assert_eq!(
                        brief,
                        full.map(|row| ThumbnailLocation {
                            rel_path: row.0.thumb_rel_path,
                            directory: Some("/example/thumbs".into())
                        }),
                        "{scope:?} {id} trash={trash}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn slow_thumbnail_does_not_overwrite_newer_pixels_or_a_new_stack_cover() -> DbResult<()> {
        let conn = sample_library()?;
        conn.execute_batch(
            "INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
             file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms,content_blake3)
             VALUES ('x','a','f','a.bmp','primary','image/bmp','bmp',200000,10,'sample',1,1,zeroblob(32));",
        )?;
        let source = load_asset_files(&conn, "a")?.remove(0);
        let stats = ThumbStatsRow {
            avg_rgb: 10,
            thumbhash: vec![1, 2],
            sharpness: 1.0,
        };
        assert_eq!(source.content_blake3, Some([0; 32]));
        conn.execute(
            "UPDATE asset_files SET content_blake3=?1 WHERE id='x'",
            params![[1u8; 32]],
        )?;
        assert!(matches!(
            record_generated_thumb(&conn, &source, None, "old.webp", &stats, 5),
            Err(DbError::NotFound(_))
        ));
        let fresh = load_asset_files(&conn, "a")?.remove(0);
        record_generated_thumb(&conn, &fresh, None, "new.webp", &stats, 6)?;
        assert!(matches!(
            record_generated_thumb(&conn, &fresh, None, "other.webp", &stats, 7),
            Err(DbError::NotFound(_))
        ));
        assert_eq!(
            conn.query_row("SELECT thumb_rel_path FROM assets WHERE id='a'", [], |r| {
                r.get::<_, String>(0)
            })?,
            "new.webp"
        );
        assert_eq!(
            conn.query_row("SELECT dhash64 FROM assets WHERE id='a'", [], |r| r
                .get::<_, i64>(0))?,
            6
        );
        Ok(())
    }

    #[test]
    fn export_groups_keep_order_companions_and_unavailable_selections() -> DbResult<()> {
        let conn = sample_library()?;
        conn.execute_batch(
            "INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
             SELECT id,id,folder_id,id||'.jpg','primary','image/jpeg','jpg',20,2,id,1,2 FROM assets;
             INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms) VALUES
             ('raw','b','f','b.dng','raw','image/dng','dng',20,2,'x',1,2),
             ('clip','a','f','a.mov','live_video','video/quicktime','mov',20,2,'y',1,2),
             ('motion','d','f','m.mov','motion_embedded','video/mp4','mov',20,2,'z',1,2);
             UPDATE asset_files SET is_missing=1 WHERE id='clip';
             UPDATE folders SET is_offline=1 WHERE id='p';",
        )?;
        let ids = ["b", "missing", "a", "t", "h", "c", "d"].map(String::from);
        let all = export_sources(&conn, &RbacScope::AdminAll, &ids, true)?;
        assert_eq!(
            all.iter().map(Vec::len).collect::<Vec<_>>(),
            [2, 0, 2, 0, 0, 1, 1]
        );
        assert!(all[0].iter().any(|f| f.relative == "b.dng"));
        assert!(all[2]
            .iter()
            .any(|f| f.relative == "a.mov" && f.unavailable));
        assert!(all[5][0].unavailable);
        let family = RbacScope::RestrictedFolders(vec!["f".into()]);
        let limited = export_sources(&conn, &family, &ids, false)?;
        assert_eq!(
            limited.iter().map(Vec::len).collect::<Vec<_>>(),
            [1, 0, 2, 0, 0, 0, 1]
        );
        assert_eq!(limited[0][0].relative, "b.jpg");
        assert_eq!(limited[0][0].root, "/f");
        Ok(())
    }

    #[test]
    fn live_stars_use_current_folder_access_and_skip_superseded_updates() -> DbResult<()> {
        let conn = sample_library()?;
        conn.execute_batch(
            "INSERT INTO users(id,username,display_name,role,pin_hash,created_at_ms,updated_at_ms)
             VALUES ('owner','owner','Owner','admin','test',1,1),('member','member','Member','viewer','test',1,1);
             INSERT INTO user_folder_acls(user_id,folder_id,granted_at_ms) VALUES ('member','f',1);",
        )?;
        let ids = ["b", "c", "a", "e", "h", "t", "missing"].map(String::from);
        let live = |user: &str, favorite| visible_favorite_changes(&conn, user, &ids, favorite);
        assert_eq!(live("owner", true)?, ["b", "c", "e"]);
        assert_eq!(live("owner", false)?, ["a"]);
        assert_eq!(live("member", true)?, ["b"]);
        assert_eq!(live("member", false)?, ["a"]);
        assert!(live("missing", true)?.is_empty());
        set_asset_favorite(&conn, &RbacScope::AdminAll, "b", false)?;
        assert!(live("member", true)?.is_empty());
        assert_eq!(live("member", false)?, ["b", "a"]);
        conn.execute("DELETE FROM user_folder_acls WHERE user_id='member'", [])?;
        assert!(live("member", false)?.is_empty());
        conn.execute("UPDATE users SET disabled_at_ms=2 WHERE id='owner'", [])?;
        assert!(live("owner", true)?.is_empty());
        Ok(())
    }

    #[test]
    fn batch_favorites_confirm_visible_photos_once_and_keep_unchanged_timestamps() -> DbResult<()> {
        let conn = sample_library()?;
        let family = RbacScope::RestrictedFolders(vec!["f".into()]);
        let mut ids = vec![String::from("d"); BATCH_IN_CHUNK];
        ids.extend(["b", "a", "c", "d", "missing", "t", "h"].map(String::from));
        let result = set_assets_favorite(&conn, &family, &ids, true)?;
        assert_eq!(result, ["d", "b", "a"]);
        let state = |id: &str| {
            conn.query_row(
                "SELECT is_favorite,updated_at_ms FROM assets WHERE id=?1",
                [id],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
            )
        };
        assert!(state("a")?.0);
        assert!(state("d")?.0);
        assert_eq!(state("b")?, (true, 1));
        assert_eq!(set_assets_favorite(&conn, &family, &ids, false)?, result);
        assert!(!state("a")?.0);
        assert_eq!(state("c")?, (true, 1));
        assert_eq!(state("t")?, (true, 1));
        assert!(set_assets_favorite(&conn, &RbacScope::AdminAll, &["h".into()], true)?.is_empty());
        assert_eq!(state("h")?, (false, 1));
        Ok(())
    }

    #[test]
    fn batch_favorites_roll_back_earlier_chunks_on_write_failure() -> DbResult<()> {
        let conn = sample_library()?;
        conn.execute_batch(
            "CREATE TRIGGER fail_favorite BEFORE UPDATE OF is_favorite ON assets
             WHEN NEW.id='d' BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
        )?;
        let mut ids = vec![String::from("a"); BATCH_IN_CHUNK];
        ids.push(String::from("d"));
        assert!(set_assets_favorite(&conn, &RbacScope::AdminAll, &ids, true).is_err());
        let selected: bool =
            conn.query_row("SELECT is_favorite FROM assets WHERE id='a'", [], |row| {
                row.get(0)
            })?;
        assert!(!selected);
        Ok(())
    }

    #[test]
    fn person_layout_selects_one_matching_version_and_preserves_the_other_versions() -> DbResult<()>
    {
        let conn = sample_library()?;
        // The normal cover is c. Only a and b have this person, with a
        // repeated detection on b and an inaccessible individual photo e.
        conn.execute_batch(
            "INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES ('person',1,1);
             INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,vector_id,created_at_ms,updated_at_ms)
             SELECT 'face-'||id,id,'person',0,0,0.2,0.2,0.95,0.9,rowid,1,1
             FROM assets WHERE id IN ('a','b','e','h','t');
             INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,vector_id,created_at_ms,updated_at_ms)
             VALUES ('second','b','person',0.4,0.4,0.2,0.2,0.95,0.9,55,1,1);",
        )?;
        let family = RbacScope::RestrictedFolders(vec!["f".into()]);
        let mut query = AssetListQuery {
            person_id: Some("person".into()),
            collapse_stacks: true,
            ..Default::default()
        };
        let check =
            |scope: &RbacScope, q: &AssetListQuery, ids: &[&str], badges: &[u32]| -> DbResult<()> {
                let layout = list_timeline_layout(&conn, scope, q)?;
                assert_eq!(layout.ids, ids);
                assert_eq!(layout.stack_counts, badges);
                let (fingerprint, hashes) = list_timeline_placeholders(&conn, scope, q)?;
                assert_eq!(fingerprint, layout.ids_fingerprint);
                assert_eq!(hashes.len(), ids.len());
                let (page, _, total) = list_assets(&conn, scope, q)?;
                assert_eq!(total, ids.len() as i64);
                assert_eq!(page.into_iter().map(|a| a.id).collect::<Vec<_>>(), ids);
                Ok(())
            };
        check(&RbacScope::AdminAll, &query, &["e", "b"], &[1, 3])?;
        check(&family, &query, &["b"], &[2])?;
        query.collapse_stacks = false;
        check(&family, &query, &["b", "a"], &[2, 2])?;
        query.collapse_stacks = true;
        query.before_ms = Some(1);
        check(&RbacScope::AdminAll, &query, &["a"], &[3])?;
        query.before_ms = None;
        query.favorite = Some(false);
        check(&family, &query, &["a"], &[2])?;
        Ok(())
    }

    #[test]
    fn timeline_counts_match_scoped_pages_and_stack_covers() -> DbResult<()> {
        let conn = sample_library()?;
        for scope in [
            RbacScope::AdminAll,
            RbacScope::RestrictedFolders(vec!["f".into()]),
            RbacScope::RestrictedFolders(vec!["p".into(), "f".into()]),
            RbacScope::RestrictedFolders(vec![]),
        ] {
            let folders = folders::list_folders(&conn, &scope)?;
            let count = count_active_assets(&conn, &scope)?;
            assert_eq!(count, folders.iter().map(|f| f.asset_count).sum::<u64>());
            for folder_id in [None, Some("f"), Some("p")] {
                for favorite in [None, Some(false), Some(true)] {
                    for collapse_stacks in [true, false] {
                        let query = AssetListQuery {
                            folder_id: folder_id.map(str::to_owned),
                            favorite,
                            collapse_stacks,
                            ..Default::default()
                        };
                        let (items, next, total) = list_assets(&conn, &scope, &query)?;
                        assert_eq!(total, items.len() as i64, "{scope:?} {query:?}");
                        assert!(next.is_none());
                        if folder_id.is_none() && favorite.is_none() && !collapse_stacks {
                            assert_eq!(count, items.len() as u64);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn timeline_cursor_keeps_total_and_visits_tied_timestamps_once() -> DbResult<()> {
        let conn = sample_library()?;
        let mut query = AssetListQuery {
            limit: 1,
            ..Default::default()
        };
        let mut ids = Vec::new();
        loop {
            let (items, next, total) = list_assets(&conn, &RbacScope::AdminAll, &query)?;
            assert_eq!(total, 3);
            ids.extend(items.into_iter().map(|item| item.id));
            assert!(ids.len() <= 3);
            query.cursor = next;
            if query.cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids, ["e", "d", "c"]);
        Ok(())
    }

    #[test]
    fn map_navigation_follows_visible_indexed_photos() -> DbResult<()> {
        use crate::repo::{insights::library_has_locations, map::sync_asset_geo};
        let conn = sample_library()?;
        sync_asset_geo(&conn, "c")?;
        assert!(library_has_locations(&conn, &RbacScope::AdminAll)?);
        assert!(!library_has_locations(
            &conn,
            &RbacScope::RestrictedFolders(vec!["f".into()])
        )?);
        conn.execute("UPDATE assets SET deleted_at_ms=42 WHERE id='c'", [])?;
        sync_asset_geo(&conn, "c")?;
        assert!(!library_has_locations(&conn, &RbacScope::AdminAll)?);
        assert_eq!(count_active_assets(&conn, &RbacScope::AdminAll)?, 4);
        assert_eq!(
            folders::get_folder_view_by_id(&conn, "p")?
                .unwrap()
                .asset_count,
            1
        );
        Ok(())
    }
}
