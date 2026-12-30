use crate::error::DbResult;
use crate::repo::{bool_to_int, now_ms, with_savepoint};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension};
use std::collections::HashMap;
use truongphoto_core::fingerprint::COMPLETE_SAMPLE_BYTES;
use truongphoto_core::models::{AssetKind, FileRole, PhotoMetaView, VideoMetaView};

/// Detailed record for one file when reconciling a change or move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingFileEntry {
    pub folder_id: String,
    pub file_id: String,
    pub asset_id: String,
    pub rel_path: String,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub partial_blake3: String,
    pub content_blake3: Option<[u8; 32]>,
    pub is_missing: bool,
    pub rescan_required: bool,
    pub file_role: String,
    pub trashed: bool,
    pub purge_claimed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentMatch {
    Same,
    Different,
    Unverified,
}

impl ExistingFileEntry {
    /// Matching edges do not prove that the middle of a larger file is unchanged.
    pub fn compare(&self, size: u64, sample: &str, full: Option<[u8; 32]>) -> ContentMatch {
        if self.file_size != size || self.partial_blake3 != sample {
            return ContentMatch::Different;
        }
        if size <= COMPLETE_SAMPLE_BYTES {
            return ContentMatch::Same;
        }
        match (self.content_blake3, full) {
            (Some(old), Some(new)) if old == new => ContentMatch::Same,
            (Some(_), Some(_)) => ContentMatch::Different,
            _ => ContentMatch::Unverified,
        }
    }
}

fn existing_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExistingFileEntry> {
    Ok(ExistingFileEntry {
        file_id: row.get(0)?,
        asset_id: row.get(1)?,
        rel_path: row.get(2)?,
        file_size: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        mtime_ms: row.get(4)?,
        partial_blake3: row.get(5)?,
        is_missing: row.get(6)?,
        content_blake3: row.get(7)?,
        file_role: row.get(8)?,
        trashed: row.get(9)?,
        purge_claimed: row.get(10)?,
        rescan_required: row.get(11)?,
        folder_id: row.get(12)?,
    })
}

/// Complete extracted file & metadata payload produced by Stage 1 ingestion.
#[derive(Debug, Clone, Default)]
pub struct IngestedFileData {
    pub asset_id_hint: Option<String>,
    pub folder_id: String,
    pub rel_path: String,
    pub mime_type: String,
    pub extension: String,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub partial_blake3: String,
    pub content_blake3: Option<[u8; 32]>,
    pub capture_at_ms: i64,
    pub capture_tz_offset_m: Option<i32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<i64>,
    pub thumb_rel_path: Option<String>,
    pub thumb_ready: bool,
    pub dhash64: Option<i64>,
    pub photo_meta: Option<PhotoMetaView>,
    pub raw_exif_json: Option<String>,
    pub video_meta: Option<VideoMetaView>,
    pub raw_probe_json: Option<String>,
    pub content_identifier: Option<String>,
    pub embedded_video_offset: Option<u64>,
    pub embedded_video_length: Option<u64>,
    pub is_raw: bool,
    pub is_video: bool,
    pub is_livp: bool,
    pub parent_dir: String,
    pub lower_stem: String,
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

fn is_companion_still_ext(ext: &str) -> bool {
    matches!(
        ext.trim().to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "heic" | "heif"
    )
}

fn non_empty_cid(cid: Option<&str>) -> Option<&str> {
    cid.map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn stem_stack_key(parent_dir: &str, lower_stem: &str) -> String {
    let norm_dir = parent_dir
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();
    let stem = lower_stem.trim().to_ascii_lowercase();
    if norm_dir.is_empty() {
        format!("stem:{stem}")
    } else {
        format!("stem:{norm_dir}/{stem}")
    }
}

fn compute_aspect_ratio(width: Option<u32>, height: Option<u32>) -> Option<f64> {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(f64::from(w) / f64::from(h)),
        _ => None,
    }
}

/// Just the metadata used during a directory walk. Keep one copy of each
/// relative path as the map key. Fetch fingerprints only for changed files.
#[derive(Debug)]
pub struct IndexedFile {
    pub file_id: String,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub is_missing: bool,
    pub rescan_required: bool,
}

pub fn list_folder_file_index(
    conn: &Connection,
    folder_id: &str,
) -> DbResult<HashMap<String, IndexedFile>> {
    let mut stmt = conn.prepare(
        "SELECT rel_path, id, file_size, mtime_ms, is_missing, rescan_required
         FROM asset_files WHERE folder_id = ?1",
    )?;
    let rows = stmt.query_map(params![folder_id], |row| {
        Ok((
            row.get(0)?,
            IndexedFile {
                file_id: row.get(1)?,
                file_size: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                mtime_ms: row.get(3)?,
                is_missing: row.get(4)?,
                rescan_required: row.get(5)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `O(log N)` lookup of a single indexed file by `(folder_id, rel_path)` using the unique index.
pub fn get_folder_file_by_rel_path(
    conn: &Connection,
    folder_id: &str,
    rel_path: &str,
) -> DbResult<Option<ExistingFileEntry>> {
    let entry = conn
        .prepare_cached(
            "SELECT af.id, af.asset_id, af.rel_path, af.file_size, af.mtime_ms, af.partial_blake3, af.is_missing,
                    af.content_blake3, af.file_role, a.deleted_at_ms IS NOT NULL, a.purge_claim <> 0, af.rescan_required, af.folder_id
             FROM asset_files af JOIN assets a ON a.id=af.asset_id
             WHERE af.folder_id=?1 AND af.rel_path=?2")?
        .query_row(
            params![folder_id, rel_path],
            existing_file,
        )
        .optional()?;
    Ok(entry)
}

/// Marks disappeared `asset_files` rows as `is_missing = 1` in bounded chunks.
pub fn mark_files_missing(conn: &Connection, file_ids: &[String], now_ms: i64) -> DbResult<usize> {
    if file_ids.is_empty() {
        return Ok(0);
    }

    let mut total_affected = 0usize;
    for chunk in file_ids.chunks(400) {
        let mut params: Vec<Value> = vec![Value::Integer(now_ms)];
        let mut placeholders = Vec::with_capacity(chunk.len());
        for (i, id) in chunk.iter().enumerate() {
            params.push(Value::Text(id.clone()));
            placeholders.push(format!("?{}", i + 2));
        }

        let sql = format!(
            "UPDATE asset_files
             SET is_missing = 1, updated_at_ms = ?1
             WHERE id IN ({}) AND is_missing = 0",
            placeholders.join(", ")
        );
        total_affected += conn.execute(&sql, params_from_iter(params))?;
    }
    Ok(total_affected)
}

/// Looks up a missing physical file matching `(partial_blake3, file_size)` for move/rename
/// re-linking: in `folder_id` first, else in any other online folder (a photo moved between two
/// library folders keeps its favourite, albums and faces). Never relinks into hidden/trashed
/// assets or out of an offline folder (an unplugged drive's photos are not "moved").
/// For older records with only a partial fingerprint, also require the same timestamp.
pub fn find_missing_by_fingerprint(
    conn: &Connection,
    folder_id: &str,
    partial_blake3: &str,
    file_size: u64,
    full: Option<[u8; 32]>,
    mtime_ms: i64,
) -> DbResult<Option<ExistingFileEntry>> {
    let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
    let entry = conn
        .prepare_cached(
            "SELECT af.id, af.asset_id, af.rel_path, af.file_size, af.mtime_ms, af.partial_blake3, af.is_missing,
                    af.content_blake3, af.file_role, a.deleted_at_ms IS NOT NULL, a.purge_claim <> 0, af.rescan_required, af.folder_id
             FROM asset_files af
             JOIN assets a ON a.id = af.asset_id
             JOIN folders f ON f.id = af.folder_id
             WHERE af.partial_blake3 = ?2
               AND af.file_size = ?3
               AND (af.content_blake3 = ?4 OR
                    (af.content_blake3 IS NULL AND af.rescan_required=0 AND (af.file_size <= ?5 OR af.mtime_ms = ?6)))
               AND af.is_missing = 1
               AND (af.folder_id = ?1 OR f.is_offline = 0)
               AND a.deleted_at_ms IS NULL
               AND a.is_hidden = 0
               AND a.purge_claim = 0
             ORDER BY (af.content_blake3 IS NOT NULL) DESC, (af.folder_id = ?1) DESC,
                      af.updated_at_ms DESC, af.id ASC
             LIMIT 1")?
        .query_row(
            params![folder_id, partial_blake3, size_i64, full, COMPLETE_SAMPLE_BYTES as i64, mtime_ms],
            existing_file,
        )
        .optional()?;
    Ok(entry)
}

/// A file recorded as present that has the given fingerprint, with its folder's root.
#[derive(Debug, Clone)]
pub struct PresentFingerprintMatch {
    pub file_id: String,
    pub root_path: String,
    pub rel_path: String,
}

/// Present (not missing) files with this fingerprint in online folders, for spotting a move whose
/// old path has not been marked missing yet (the two folders' watchers race). At most 8 rows.
pub fn list_present_by_fingerprint(
    conn: &Connection,
    partial_blake3: &str,
    file_size: u64,
    full: Option<[u8; 32]>,
    mtime_ms: i64,
) -> DbResult<Vec<PresentFingerprintMatch>> {
    let size_i64 = i64::try_from(file_size).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(
        "SELECT af.id, f.root_path, af.rel_path
         FROM asset_files af
         JOIN assets a ON a.id = af.asset_id
         JOIN folders f ON f.id = af.folder_id
         WHERE af.partial_blake3 = ?1
           AND af.file_size = ?2
           AND (af.content_blake3 = ?3 OR
                (af.content_blake3 IS NULL AND af.rescan_required=0 AND (af.file_size <= ?4 OR af.mtime_ms = ?5)))
           AND af.is_missing = 0
           AND f.is_offline = 0
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND a.purge_claim = 0
         LIMIT 8",
    )?;
    let rows = stmt.query_map(
        params![
            partial_blake3,
            size_i64,
            full,
            COMPLETE_SAMPLE_BYTES as i64,
            mtime_ms
        ],
        |row| {
            Ok(PresentFingerprintMatch {
                file_id: row.get(0)?,
                root_path: row.get(1)?,
                rel_path: row.get(2)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Whether any recorded file of `folder_id` lies under the folder `rel_dir` (relative path).
pub fn folder_has_files_under(conn: &Connection, folder_id: &str, rel_dir: &str) -> DbResult<bool> {
    let escaped = rel_dir
        .trim_end_matches('/')
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("{escaped}/%");
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM asset_files
                           WHERE folder_id = ?1 AND rel_path LIKE ?2 ESCAPE '\\')",
        params![folder_id, pattern],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

/// Re-links a previously missing `asset_files` row to a moved/renamed path, preserving its `asset_id`.
pub fn relink_moved_file(
    conn: &Connection,
    file_id: &str,
    new_folder_id: &str,
    new_rel_path: &str,
    new_mtime_ms: i64,
    now_ms: i64,
) -> DbResult<String> {
    Ok(super::file_moves::move_file(
        conn,
        file_id,
        new_folder_id,
        new_rel_path,
        new_mtime_ms,
        now_ms,
        None,
    )?
    .asset_id)
}

fn upsert_photo_meta(
    conn: &Connection,
    asset_id: &str,
    meta: &PhotoMetaView,
    raw_exif_json: Option<&str>,
) -> DbResult<()> {
    conn.execute(
        "INSERT INTO deterministic_photo_meta (
            asset_id, camera_make, camera_model, lens_model,
            focal_length_mm, focal_length_35mm, aperture_f, shutter_speed_sec,
            iso, orientation, color_space, gps_lat, gps_lon, gps_alt_m,
            geo_city, geo_admin1, geo_country, geo_country_code,
            taken_at_ms, software, exif_modified_at_ms, taken_at_has_subsec, raw_exif_json
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23
         )
         ON CONFLICT(asset_id) DO UPDATE SET
            camera_make = excluded.camera_make,
            camera_model = excluded.camera_model,
            lens_model = excluded.lens_model,
            focal_length_mm = excluded.focal_length_mm,
            focal_length_35mm = excluded.focal_length_35mm,
            aperture_f = excluded.aperture_f,
            shutter_speed_sec = excluded.shutter_speed_sec,
            iso = excluded.iso,
            orientation = excluded.orientation,
            color_space = excluded.color_space,
            gps_lat = excluded.gps_lat,
            gps_lon = excluded.gps_lon,
            gps_alt_m = excluded.gps_alt_m,
            geo_city = excluded.geo_city,
            geo_admin1 = excluded.geo_admin1,
            geo_country = excluded.geo_country,
            geo_country_code = excluded.geo_country_code,
            taken_at_ms = excluded.taken_at_ms,
            software = excluded.software,
            exif_modified_at_ms = excluded.exif_modified_at_ms,
            taken_at_has_subsec = excluded.taken_at_has_subsec,
            raw_exif_json = COALESCE(excluded.raw_exif_json, deterministic_photo_meta.raw_exif_json)",
        params![
            asset_id,
            meta.camera_make,
            meta.camera_model,
            meta.lens_model,
            meta.focal_length_mm,
            meta.focal_length_35mm.map(i64::from),
            meta.aperture_f,
            meta.shutter_speed_sec,
            meta.iso.map(i64::from),
            meta.orientation.map(i64::from),
            meta.color_space,
            meta.gps_lat,
            meta.gps_lon,
            meta.gps_alt_m,
            meta.geo_city,
            meta.geo_admin1,
            meta.geo_country,
            meta.geo_country_code,
            meta.taken_at_ms,
            meta.software,
            meta.exif_modified_at_ms,
            bool_to_int(meta.taken_at_has_subsec),
            raw_exif_json,
        ],
    )?;
    Ok(())
}

fn upsert_video_meta(
    conn: &Connection,
    asset_id: &str,
    meta: &VideoMetaView,
    raw_probe_json: Option<&str>,
) -> DbResult<()> {
    conn.execute(
        "INSERT INTO deterministic_video_meta (
            asset_id, duration_ms, video_codec, audio_codec, fps, bitrate_bps,
            bit_depth, color_transfer, color_primaries, is_hdr, rotation,
            gps_lat, gps_lon, geo_city, geo_admin1, geo_country, geo_country_code,
            taken_at_ms, raw_probe_json
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, ?17, ?18, ?19
         )
         ON CONFLICT(asset_id) DO UPDATE SET
            duration_ms = excluded.duration_ms,
            video_codec = excluded.video_codec,
            audio_codec = excluded.audio_codec,
            fps = excluded.fps,
            bitrate_bps = excluded.bitrate_bps,
            bit_depth = excluded.bit_depth,
            color_transfer = excluded.color_transfer,
            color_primaries = excluded.color_primaries,
            is_hdr = excluded.is_hdr,
            rotation = excluded.rotation,
            gps_lat = excluded.gps_lat,
            gps_lon = excluded.gps_lon,
            geo_city = excluded.geo_city,
            geo_admin1 = excluded.geo_admin1,
            geo_country = excluded.geo_country,
            geo_country_code = excluded.geo_country_code,
            taken_at_ms = excluded.taken_at_ms,
            raw_probe_json = COALESCE(excluded.raw_probe_json, deterministic_video_meta.raw_probe_json)",
        params![
            asset_id,
            meta.duration_ms,
            meta.video_codec,
            meta.audio_codec,
            meta.fps,
            meta.bitrate_bps.and_then(|v| i64::try_from(v).ok()),
            meta.bit_depth.map(i64::from),
            meta.color_transfer,
            meta.color_primaries,
            bool_to_int(meta.is_hdr),
            meta.rotation,
            meta.gps_lat,
            meta.gps_lon,
            meta.geo_city,
            meta.geo_admin1,
            meta.geo_country,
            meta.geo_country_code,
            meta.taken_at_ms,
            raw_probe_json,
        ],
    )?;
    Ok(())
}

fn persist_side_metadata(
    conn: &Connection,
    asset_id: &str,
    data: &IngestedFileData,
) -> DbResult<()> {
    if let Some(pm) = &data.photo_meta {
        upsert_photo_meta(conn, asset_id, pm, data.raw_exif_json.as_deref())?;
    }
    if let Some(vm) = &data.video_meta {
        upsert_video_meta(conn, asset_id, vm, data.raw_probe_json.as_deref())?;
    }
    Ok(())
}

struct NewAssetRow<'a> {
    asset_id: &'a str,
    kind: AssetKind,
    primary_file_id: &'a str,
    stack_key: Option<&'a str>,
    is_favorite: bool,
    data: &'a IngestedFileData,
    duration_override: Option<i64>,
    now: i64,
}

fn insert_asset_row(conn: &Connection, row: NewAssetRow<'_>) -> DbResult<()> {
    let aspect_ratio = compute_aspect_ratio(row.data.width, row.data.height);
    let duration_ms = row
        .duration_override
        .or(row.data.duration_ms)
        .or_else(|| row.data.video_meta.as_ref().map(|v| v.duration_ms));
    conn.execute(
        "INSERT INTO assets (
            id, folder_id, kind, primary_file_id, stack_key,
            capture_at_ms, capture_tz_offset_m, width, height, duration_ms, aspect_ratio,
            is_favorite, is_hidden, thumb_rel_path, thumb_ready, dhash64, ai_stage,
            created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, 0, ?13, ?14, ?15, 0, ?16, ?16
         )",
        params![
            row.asset_id,
            row.data.folder_id,
            row.kind.as_str(),
            row.primary_file_id,
            row.stack_key,
            row.data.capture_at_ms,
            row.data.capture_tz_offset_m.map(i64::from),
            row.data.width.map(i64::from),
            row.data.height.map(i64::from),
            duration_ms,
            aspect_ratio,
            bool_to_int(row.is_favorite),
            row.data.thumb_rel_path,
            bool_to_int(row.data.thumb_ready),
            row.data.dhash64,
            row.now,
        ],
    )?;
    Ok(())
}

struct NewAssetFileRow<'a> {
    file_id: &'a str,
    asset_id: &'a str,
    role: FileRole,
    data: &'a IngestedFileData,
    ext: &'a str,
    cid: Option<&'a str>,
    now: i64,
}

fn insert_asset_file_row(conn: &Connection, row: NewAssetFileRow<'_>) -> DbResult<()> {
    let size_i64 = i64::try_from(row.data.file_size).unwrap_or(i64::MAX);
    let emb_off = row
        .data
        .embedded_video_offset
        .and_then(|v| i64::try_from(v).ok());
    let emb_len = row
        .data
        .embedded_video_length
        .and_then(|v| i64::try_from(v).ok());

    conn.execute(
        "INSERT INTO asset_files (
            id, asset_id, folder_id, rel_path, file_role, mime_type, extension,
            file_size, mtime_ms, partial_blake3, content_identifier,
            embedded_video_offset, embedded_video_length, is_missing,
            created_at_ms, updated_at_ms, content_blake3
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, ?14, ?14, ?15
         )",
        params![
            row.file_id,
            row.asset_id,
            row.data.folder_id,
            row.data.rel_path,
            row.role.as_str(),
            row.data.mime_type,
            row.ext,
            size_i64,
            row.data.mtime_ms,
            row.data.partial_blake3,
            row.cid,
            emb_off,
            emb_len,
            row.now,
            row.data.content_blake3,
        ],
    )?;
    Ok(())
}

fn find_live_still_partner_for_video(
    conn: &Connection,
    data: &IngestedFileData,
    cid: Option<&str>,
    stack_key: &str,
) -> DbResult<Option<String>> {
    // Priority 1: identical non-empty content_identifier in same folder_id
    if let Some(cid_val) = cid {
        let matched: Option<String> = conn
            .query_row(
                "SELECT a.id
                 FROM asset_files af
                 JOIN assets a ON a.id = af.asset_id
                 WHERE af.folder_id = ?1
                   AND af.content_identifier = ?2
                   AND af.is_missing = 0
                   AND af.file_role = 'primary'
                   AND a.kind = 'photo'
                   AND a.deleted_at_ms IS NULL
                   AND a.is_hidden = 0
                 LIMIT 1",
                params![data.folder_id, cid_val],
                |row| row.get(0),
            )
            .optional()?;
        if matched.is_some() {
            return Ok(matched);
        }
    }

    // Priority 2: same (folder_id, parent_dir, lower_stem) ONLY IF |still_ts - video_ts| <= 2000ms
    // AND video_duration_ms <= 6000ms.
    let video_duration_ms = data
        .duration_ms
        .or_else(|| data.video_meta.as_ref().map(|v| v.duration_ms));
    let Some(dur) = video_duration_ms else {
        return Ok(None);
    };
    if dur > 6000 {
        return Ok(None);
    }

    let video_ts = data
        .video_meta
        .as_ref()
        .and_then(|v| v.taken_at_ms)
        .unwrap_or(data.capture_at_ms);

    let mut stmt = conn.prepare(
        "SELECT
            a.id,
            a.capture_at_ms,
            pm.taken_at_ms,
            af.extension,
            af.content_identifier
         FROM assets a
         JOIN asset_files af ON af.id = a.primary_file_id
         LEFT JOIN deterministic_photo_meta pm ON pm.asset_id = a.id
         WHERE a.folder_id = ?1
           AND a.stack_key = ?2
           AND a.kind = 'photo'
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND af.is_missing = 0",
    )?;
    let rows = stmt.query_map(params![data.folder_id, stack_key], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;

    for row in rows {
        let (asset_id, asset_capture_ms, taken_at_ms, ext, cand_cid) = row?;
        if is_raw_extension(&ext) || ext.eq_ignore_ascii_case("livp") {
            continue;
        }
        if let (Some(c1), Some(c2)) = (cid, non_empty_cid(cand_cid.as_deref())) {
            if c1 != c2 {
                continue;
            }
        }
        let still_ts = taken_at_ms.unwrap_or(asset_capture_ms);
        if (still_ts - video_ts).abs() <= 2000 {
            return Ok(Some(asset_id));
        }
    }

    Ok(None)
}

struct TempVideoCandidate {
    asset_id: String,
    file_id: String,
    duration_ms: Option<i64>,
    is_favorite: bool,
    thumb_rel_path: Option<String>,
    thumb_ready: bool,
}

fn find_live_video_partner_for_still(
    conn: &Connection,
    data: &IngestedFileData,
    cid: Option<&str>,
    stack_key: &str,
) -> DbResult<Option<TempVideoCandidate>> {
    // Priority 1: identical non-empty content_identifier in same folder_id
    if let Some(cid_val) = cid {
        let matched: Option<TempVideoCandidate> = conn
            .query_row(
                "SELECT
                    a.id,
                    af.id,
                    COALESCE(vm.duration_ms, a.duration_ms),
                    a.is_favorite,
                    a.thumb_rel_path,
                    a.thumb_ready
                 FROM asset_files af
                 JOIN assets a ON a.id = af.asset_id
                 LEFT JOIN deterministic_video_meta vm ON vm.asset_id = a.id
                 WHERE af.folder_id = ?1
                   AND af.content_identifier = ?2
                   AND af.is_missing = 0
                   AND a.kind = 'video'
                   AND a.deleted_at_ms IS NULL
                   AND a.is_hidden = 0
                 LIMIT 1",
                params![data.folder_id, cid_val],
                |row| {
                    Ok(TempVideoCandidate {
                        asset_id: row.get(0)?,
                        file_id: row.get(1)?,
                        duration_ms: row.get(2)?,
                        is_favorite: row.get::<_, i64>(3)? != 0,
                        thumb_rel_path: row.get(4)?,
                        thumb_ready: row.get::<_, i64>(5)? != 0,
                    })
                },
            )
            .optional()?;
        if matched.is_some() {
            return Ok(matched);
        }
    }

    // Priority 2: same (folder_id, parent_dir, lower_stem) ONLY IF |still_ts - video_ts| <= 2000ms
    // AND video_duration_ms <= 6000ms.
    let still_ts = data
        .photo_meta
        .as_ref()
        .and_then(|p| p.taken_at_ms)
        .unwrap_or(data.capture_at_ms);

    let mut stmt = conn.prepare(
        "SELECT
            a.id,
            af.id,
            COALESCE(vm.duration_ms, a.duration_ms),
            a.capture_at_ms,
            vm.taken_at_ms,
            af.content_identifier,
            a.is_favorite,
            a.thumb_rel_path,
            a.thumb_ready
         FROM assets a
         JOIN asset_files af ON af.id = a.primary_file_id
         LEFT JOIN deterministic_video_meta vm ON vm.asset_id = a.id
         WHERE a.folder_id = ?1
           AND a.stack_key = ?2
           AND a.kind = 'video'
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND af.is_missing = 0",
    )?;
    let rows = stmt.query_map(params![data.folder_id, stack_key], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, i64>(6)? != 0,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, i64>(8)? != 0,
        ))
    })?;

    for row in rows {
        let (
            asset_id,
            file_id,
            dur_opt,
            vid_capture_ms,
            vid_taken_ms,
            cand_cid,
            is_favorite,
            thumb_rel_path,
            thumb_ready,
        ) = row?;

        if let (Some(c1), Some(c2)) = (cid, non_empty_cid(cand_cid.as_deref())) {
            if c1 != c2 {
                continue;
            }
        }
        let Some(dur) = dur_opt else {
            continue;
        };
        if dur > 6000 {
            continue;
        }
        let video_ts = vid_taken_ms.unwrap_or(vid_capture_ms);
        if (still_ts - video_ts).abs() <= 2000 {
            return Ok(Some(TempVideoCandidate {
                asset_id,
                file_id,
                duration_ms: Some(dur),
                is_favorite,
                thumb_rel_path,
                thumb_ready,
            }));
        }
    }

    Ok(None)
}

fn find_raw_companion_candidate(
    conn: &Connection,
    folder_id: &str,
    stack_key: &str,
    want_raw: bool,
) -> DbResult<Option<(String, String, bool)>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, af.id, af.extension, a.thumb_ready
         FROM assets a
         JOIN asset_files af ON af.id = a.primary_file_id
         WHERE a.folder_id = ?1
           AND a.stack_key = ?2
           AND a.kind = 'photo'
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND af.is_missing = 0",
    )?;
    let rows = stmt.query_map(params![folder_id, stack_key], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)? != 0,
        ))
    })?;

    for row in rows {
        let (asset_id, file_id, ext, thumb_ready) = row?;
        let matches = if want_raw {
            is_raw_extension(&ext)
        } else {
            is_companion_still_ext(&ext)
        };
        if matches {
            return Ok(Some((asset_id, file_id, thumb_ready)));
        }
    }

    Ok(None)
}

fn merge_temp_video_into_still_asset(
    conn: &Connection,
    still_asset_id: &str,
    temp_video_asset_id: &str,
) -> DbResult<()> {
    conn.execute(
        "UPDATE deterministic_video_meta SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO album_assets (album_id, asset_id, position, added_by, added_at_ms)
         SELECT album_id, ?1, position, added_by, added_at_ms
         FROM album_assets
         WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE albums SET cover_asset_id = ?1 WHERE cover_asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO media_tags (
            asset_id, tag, source, state, confidence, model_id,
            created_by, created_at_ms, updated_at_ms
         )
         SELECT ?1, tag, source, state, confidence, model_id, created_by, created_at_ms, updated_at_ms
         FROM media_tags
         WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE user_overrides SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE lru_cache_entries SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE faces SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE ocr_documents SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "UPDATE video_keyframes SET asset_id = ?1 WHERE asset_id = ?2",
        params![still_asset_id, temp_video_asset_id],
    )?;
    conn.execute(
        "DELETE FROM assets WHERE id = ?1",
        params![temp_video_asset_id],
    )?;
    Ok(())
}

/// Idempotently ingests a single physical file and reconciles Live Photo / Motion Photo /
/// RAW+JPEG stacks in an order-independent atomic savepoint, returning the logical `asset_id`.
pub fn reconcile_ingested_file(conn: &Connection, data: &IngestedFileData) -> DbResult<String> {
    Ok(reconcile_with_revision(conn, data)?.0)
}

/// The second result tracks changes to a previous media revision. Only the
/// writer knows whether another file has already arrived and formed a pair.
fn reconcile_with_revision(conn: &Connection, data: &IngestedFileData) -> DbResult<(String, bool)> {
    with_savepoint(conn, "reconcile_ingested_file", || {
        let (asset_id, replaced) = reconcile_ingested_file_inner(conn, data)?;
        // Keep `assets.capture_at_ms` synchronized with effective metadata/overrides so indexed
        // timeline keyset pagination and bucket queries remain consistent with `v_assets_effective`.
        conn.execute(
            "UPDATE assets
             SET capture_at_ms = COALESCE(
                 (SELECT o.capture_at_ms FROM user_overrides o WHERE o.asset_id = assets.id),
                 (SELECT p.taken_at_ms FROM deterministic_photo_meta p WHERE p.asset_id = assets.id),
                 (SELECT v.taken_at_ms FROM deterministic_video_meta v WHERE v.asset_id = assets.id),
                 capture_at_ms
             )
             WHERE id = ?1",
            params![&asset_id],
        )?;
        crate::repo::map::sync_asset_geo(conn, &asset_id)?;
        crate::repo::stacks::reconcile_stacks_for_asset(conn, &asset_id)?;
        Ok((asset_id, replaced))
    })
}

/// Disk work can be scheduled after the enclosing write commits.
pub struct ScannedFile {
    pub asset_id: String,
    pub replaced: bool,
    pub obsolete_thumbnails: Vec<String>,
    pub obsolete_cache: Vec<truongphoto_core::LruCacheEntry>,
}

/// Record the file, its placeholder and the exact outputs it replaces in
/// the same transaction. A new viewer can start creating its own cache
/// entries as soon as this transaction commits.
pub fn reconcile_scanned_file(
    conn: &rusqlite::Transaction<'_>,
    data: &IngestedFileData,
    stats: Option<&crate::repo::assets::ThumbStatsRow>,
) -> DbResult<ScannedFile> {
    record_scan(conn, data, stats, false)
}

/// Explicit repair of one byte-identical camera original. Routine scans
/// must leave an unchanged file and its thumbnail alone.
pub fn rebuild_raw_preview(
    conn: &rusqlite::Transaction<'_>,
    data: &IngestedFileData,
    stats: &crate::repo::assets::ThumbStatsRow,
) -> DbResult<ScannedFile> {
    record_scan(conn, data, Some(stats), true)
}

fn record_scan(
    conn: &rusqlite::Transaction<'_>,
    data: &IngestedFileData,
    stats: Option<&crate::repo::assets::ThumbStatsRow>,
    rebuild_raw: bool,
) -> DbResult<ScannedFile> {
    let before = thumbs_ingest_may_replace(
        conn,
        &data.folder_id,
        &data.rel_path,
        &data.parent_dir,
        &data.lower_stem,
        data.content_identifier.as_deref(),
    )?;
    if rebuild_raw {
        let old = get_folder_file_by_rel_path(conn, &data.folder_id, &data.rel_path)?
            .filter(|f| {
                data.is_raw
                    && data.thumb_ready
                    && data.thumb_rel_path.is_some()
                    && !f.trashed
                    && !f.purge_claimed
                    && !f.is_missing
                    && f.file_role == FileRole::Primary.as_str()
                    && f.compare(data.file_size, &data.partial_blake3, data.content_blake3)
                        == ContentMatch::Same
            })
            .ok_or_else(|| {
                crate::DbError::Transaction("Original changed during RAW refresh".into())
            })?;
        let (previous_orientation, previous_hash): (Option<u16>, Option<i64>) = conn.query_row(
            "SELECT p.orientation, a.dhash64 FROM assets a
             LEFT JOIN deterministic_photo_meta p ON p.asset_id=a.id WHERE a.id=?1",
            [&old.asset_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let orientation = data.photo_meta.as_ref().and_then(|p| p.orientation);
        // A metadata-only repair keeps people and text. A different display
        // orientation or replacement of a DNG mask can invalidate face boxes.
        let rotated = orientation.is_some_and(|o| o != previous_orientation.unwrap_or(1));
        let could_have_mask = data.extension.eq_ignore_ascii_case("dng");
        if (rotated || could_have_mask) && previous_hash != data.dhash64 {
            forget_vision_results(conn, &old.asset_id, now_ms())?;
        } else {
            conn.execute(
                "UPDATE assets SET media_revision=media_revision+1 WHERE id=?1",
                [&old.asset_id],
            )?;
        }
    }
    let (id, replaced) = reconcile_with_revision(conn, data)?;
    let replaced = replaced || rebuild_raw;
    let own = data.thumb_rel_path.as_deref();
    let adopted = match (stats, own) {
        (Some(stats), Some(rel)) => {
            crate::repo::assets::set_asset_thumb_stats_for_thumb(conn, &id, stats, rel)?
        }
        _ => false,
    };

    // The usual case is a new file whose own preview was accepted. A
    // companion can instead adopt a previous thumbnail or keep the still.
    let mut obsolete_thumbnails = Vec::new();
    if !before.is_empty() || (own.is_some() && !adopted) {
        let mut ids: Vec<_> = before.iter().map(|(id, _)| id.clone()).collect();
        if !ids.contains(&id) {
            ids.push(id.clone());
        }
        let current = current_thumbs(conn, &ids)?;
        for path in before
            .into_iter()
            .map(|(_, rel)| rel)
            .chain(data.thumb_rel_path.iter().cloned())
        {
            if !current
                .iter()
                .any(|(_, adopted)| adopted.as_ref() == Some(&path))
                && !obsolete_thumbnails.contains(&path)
            {
                obsolete_thumbnails.push(path);
            }
        }
    }

    let obsolete_cache = if replaced {
        crate::repo::cache::remove_cache_entries_for_asset(conn, &id)?
    } else {
        Vec::new()
    };
    Ok(ScannedFile {
        asset_id: id,
        replaced,
        obsolete_thumbnails,
        obsolete_cache,
    })
}

/// The thumbnails of the photos that ingesting a file could change: the photo already at
/// `(folder_id, rel_path)`, and the same-name or same-Live-Photo partners in the folder it may
/// join or merge with. As `(asset_id, thumb_rel_path)`. Read before [`reconcile_ingested_file`]
/// and compared with [`current_thumbs`] after it, so a thumbnail no photo uses any more can be
/// deleted from disk.
pub fn thumbs_ingest_may_replace(
    conn: &Connection,
    folder_id: &str,
    rel_path: &str,
    parent_dir: &str,
    lower_stem: &str,
    content_identifier: Option<&str>,
) -> DbResult<Vec<(String, String)>> {
    let stack_key = stem_stack_key(parent_dir, lower_stem);
    let cid = non_empty_cid(content_identifier);
    let mut stmt = conn.prepare_cached(
        "SELECT id, thumb_rel_path FROM assets
         WHERE thumb_rel_path IS NOT NULL
           AND id IN (
               SELECT asset_id FROM asset_files WHERE folder_id = ?1 AND rel_path = ?2
               UNION
               SELECT id FROM assets WHERE folder_id = ?1 AND stack_key = ?3
               UNION
               SELECT asset_id FROM asset_files WHERE folder_id = ?1 AND content_identifier = ?4
           )",
    )?;
    let rows = stmt
        .query_map(params![folder_id, rel_path, stack_key, cid], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The thumbnail each of `asset_ids` uses now, `None` when it has none or no longer exists.
pub fn current_thumbs(
    conn: &Connection,
    asset_ids: &[String],
) -> DbResult<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare_cached("SELECT thumb_rel_path FROM assets WHERE id = ?1")?;
    let mut out = Vec::with_capacity(asset_ids.len());
    for id in asset_ids {
        let thumb: Option<String> = stmt
            .query_row(params![id], |row| row.get(0))
            .optional()?
            .flatten();
        out.push((id.clone(), thumb));
    }
    Ok(out)
}

/// Keep an ambiguous external write out of disk cleanup even if the
/// editor restored the timestamp. The next scan after Restore reads it.
pub fn require_rescan_after_restore(conn: &Connection, old: &ExistingFileEntry) -> DbResult<bool> {
    Ok(conn.execute(
        "UPDATE asset_files SET rescan_required=1
         WHERE id=?1 AND asset_id=?2 AND mtime_ms=?3 AND partial_blake3=?4
           AND content_blake3 IS NULL AND EXISTS (
              SELECT 1 FROM assets a WHERE a.id=?2 AND a.deleted_at_ms IS NOT NULL AND a.purge_claim=0
           )",
        params![old.file_id, old.asset_id, old.mtime_ms, old.partial_blake3],
    )? != 0)
}

/// Update the clock only after comparing all bytes. If a concurrent change
/// won the race, let the normal reconciliation path re-check the current row.
pub fn touch_unchanged_file(
    conn: &Connection,
    old: &ExistingFileEntry,
    mtime_ms: i64,
) -> DbResult<Option<String>> {
    let size = i64::try_from(old.file_size).unwrap_or(i64::MAX);
    Ok(conn
        .query_row(
            "UPDATE asset_files SET mtime_ms = ?1, is_missing = 0, rescan_required=0
             WHERE id = ?2 AND asset_id = ?3 AND file_size = ?4 AND mtime_ms = ?5
               AND partial_blake3 = ?6 AND content_blake3 IS ?7 AND is_missing = ?9 AND rel_path=?10 AND rescan_required=0
               AND (file_size <= ?8 OR content_blake3 IS NOT NULL)
             RETURNING asset_id",
            params![
                mtime_ms,
                old.file_id,
                old.asset_id,
                size,
                old.mtime_ms,
                old.partial_blake3,
                old.content_blake3,
                COMPLETE_SAMPLE_BYTES as i64,
                old.is_missing,
                old.rel_path
            ],
            |row| row.get(0),
        )
        .optional()?)
}

/// Called inside the file reconciliation savepoint. No stale thumbnail, face
/// or search mapping should identify the replacement as the former photo.
pub(crate) fn forget_vision_results(
    conn: &Connection,
    asset_id: &str,
    now_ms: i64,
) -> DbResult<()> {
    // Several saves may land before the next analysis pass. A second
    // invalidation has no current detections to transfer and must not
    // erase the only copy of a confirmed assignment or a false positive.
    conn.execute(
        "DELETE FROM previous_face_choices WHERE asset_id=?1
         AND EXISTS(SELECT 1 FROM faces WHERE asset_id=?1 AND assigned_by='manual' AND vector_id IS NOT NULL)",
        [asset_id],
    )?;
    conn.execute(
        "INSERT INTO previous_face_choices
        SELECT asset_id,person_id,vector_id,bbox_x,bbox_y,bbox_w,bbox_h,ignored FROM faces
        WHERE asset_id=?1 AND assigned_by='manual' AND vector_id IS NOT NULL",
        [asset_id],
    )?;
    conn.execute("INSERT OR IGNORE INTO pending_centroids SELECT person_id FROM faces WHERE asset_id=?1 AND person_id IS NOT NULL",[asset_id])?;
    conn.execute("UPDATE people SET cover_face_id=NULL WHERE cover_face_id IN (SELECT id FROM faces WHERE asset_id=?1)",[asset_id])?;
    conn.execute("DELETE FROM faces WHERE asset_id=?1", [asset_id])?;
    conn.execute(
        "DELETE FROM vision_embeddings WHERE asset_id=?1",
        [asset_id],
    )?;
    conn.execute("DELETE FROM ocr_documents WHERE asset_id=?1", [asset_id])?;
    conn.execute(
        "DELETE FROM ai_skipped_assets WHERE asset_id=?1",
        [asset_id],
    )?;
    conn.execute("DELETE FROM analysis_status WHERE asset_id=?1", [asset_id])?;
    conn.execute(
        "DELETE FROM media_tags WHERE asset_id=?1 AND source='ai' AND state='active'",
        [asset_id],
    )?;
    conn.execute(
        "UPDATE assets SET ai_stage=MIN(ai_stage,1),updated_at_ms=?2,media_revision=media_revision+1,
            thumb_ready=0,thumb_rel_path=NULL,thumbhash=NULL,avg_rgb=NULL,
            sharpness=NULL,dhash64=NULL WHERE id=?1",
        params![asset_id, now_ms],
    )?;
    Ok(())
}

/// A replacement with no EXIF must not inherit the previous date or map
/// position. Keep user_overrides and the other half of a Live Photo intact.
fn retire_replaced_metadata(
    conn: &Connection,
    id: &str,
    role: &str,
    data: &IngestedFileData,
) -> DbResult<()> {
    // Upserts deliberately keep existing raw probe/EXIF fields on partial
    // updates. For a different file, those fields are no longer valid.
    if !data.is_video {
        conn.execute(
            "DELETE FROM deterministic_photo_meta WHERE asset_id=?1",
            [id],
        )?;
    }
    if data.is_video || data.is_livp {
        conn.execute(
            "DELETE FROM deterministic_video_meta WHERE asset_id=?1",
            [id],
        )?;
    } else if role == FileRole::Primary.as_str() {
        conn.execute(
            "DELETE FROM deterministic_video_meta WHERE asset_id=?1 AND EXISTS
              (SELECT 1 FROM assets WHERE id=?1 AND kind='motion_photo')",
            [id],
        )?;
    }
    if matches!(role, "primary" | "jpeg_companion" | "raw") {
        // The new main file can lose an embedded motion clip. A Live Photo
        // with a separate movie retains the movie's duration.
        conn.execute(
            "UPDATE assets SET width=NULL,height=NULL,aspect_ratio=NULL,capture_tz_offset_m=NULL,
              duration_ms=CASE WHEN kind='live_photo' AND NOT ?2 THEN duration_ms END,
              kind=CASE WHEN kind='motion_photo' THEN 'photo' ELSE kind END WHERE id=?1",
            params![id, data.is_livp],
        )?;
    } else if role == FileRole::LiveVideo.as_str() {
        conn.execute("UPDATE assets SET duration_ms=NULL WHERE id=?1", [id])?;
    }
    Ok(())
}

fn reconcile_ingested_file_inner(
    conn: &Connection,
    data: &IngestedFileData,
) -> DbResult<(String, bool)> {
    let ext = data.extension.trim().to_ascii_lowercase();
    let cid = non_empty_cid(data.content_identifier.as_deref());
    let stack_key = stem_stack_key(&data.parent_dir, &data.lower_stem);
    let now = now_ms();

    // Idempotent update if `(folder_id, rel_path)` already exists in `asset_files`.
    if let Some(existing) = get_folder_file_by_rel_path(conn, &data.folder_id, &data.rel_path)? {
        let comparison =
            existing.compare(data.file_size, &data.partial_blake3, data.content_blake3);
        // Never bless an uncertain replacement for disk removal. A restore and
        // rescan can refresh older records without a whole-library conversion.
        if existing.purge_claimed {
            return Ok((existing.asset_id, false));
        }
        if existing.trashed && comparison == ContentMatch::Unverified {
            require_rescan_after_restore(conn, &existing)?;
            return Ok((existing.asset_id, false));
        }
        let existing_file_id = existing.file_id;
        let existing_asset_id = existing.asset_id;
        let existing_role = existing.file_role;
        // Match the preview and AI source. A changed RAW still invalidates
        // full-resolution conversions, but it does not replace the visible
        // companion, reset its face assignments or overwrite its dimensions.
        // A temporarily missing companion keeps its place until the move
        // grace period expires. Its return may take the unchanged-file path.
        let raw_behind_companion = existing_role == FileRole::Raw.as_str()
            && conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM asset_files
                  WHERE asset_id=?1 AND file_role='jpeg_companion')",
                )?
                .query_row([&existing_asset_id], |r| r.get::<_, bool>(0))?;
        let replaced = comparison != ContentMatch::Same;
        if replaced {
            if !raw_behind_companion {
                retire_replaced_metadata(conn, &existing_asset_id, &existing_role, data)?;
            }
            if !raw_behind_companion
                && matches!(existing_role.as_str(), "primary" | "raw" | "jpeg_companion")
            {
                forget_vision_results(conn, &existing_asset_id, now)?;
            } else {
                conn.execute("UPDATE assets SET media_revision=media_revision+1,updated_at_ms=?1 WHERE id=?2",params![now,existing_asset_id])?;
            }
            // A positively identified replacement is a new file. Do not leave
            // it behind in Trash where it could be permanently removed.
            if existing.trashed {
                conn.execute(
                    "UPDATE assets SET deleted_at_ms = NULL, deleted_by = NULL, updated_at_ms = ?1
                     WHERE id = ?2 AND deleted_at_ms IS NOT NULL AND purge_claim = 0",
                    params![now, existing_asset_id],
                )?;
            }
        }
        let size_i64 = i64::try_from(data.file_size).unwrap_or(i64::MAX);
        let emb_off = data
            .embedded_video_offset
            .and_then(|v| i64::try_from(v).ok());
        let emb_len = data
            .embedded_video_length
            .and_then(|v| i64::try_from(v).ok());

        conn.execute(
            "UPDATE asset_files
                 SET mime_type = ?1,
                     extension = ?2,
                     file_size = ?3,
                     mtime_ms = ?4,
                     partial_blake3 = ?5,
                     content_identifier = ?6,
                     embedded_video_offset = ?7,
                     embedded_video_length = ?8,
                     is_missing = 0,
                     updated_at_ms = ?9,
                     content_blake3 = ?11,
                     rescan_required = 0
                 WHERE id = ?10",
            params![
                data.mime_type,
                ext,
                size_i64,
                data.mtime_ms,
                data.partial_blake3,
                cid,
                emb_off,
                emb_len,
                now,
                existing_file_id,
                data.content_blake3,
            ],
        )?;

        if raw_behind_companion {
            return Ok((existing_asset_id, replaced));
        }
        let duration_ms = data
            .duration_ms
            .or_else(|| data.video_meta.as_ref().map(|v| v.duration_ms));
        if matches!(existing_role.as_str(), "primary" | "raw" | "jpeg_companion") {
            let aspect_ratio = compute_aspect_ratio(data.width, data.height);
            let upgraded_kind: Option<&str> = if existing_role == FileRole::Primary.as_str()
                && !data.is_video
                && !data.is_raw
                && !data.is_livp
                && data.embedded_video_offset.is_some()
                && data.embedded_video_length.is_some()
            {
                Some(AssetKind::MotionPhoto.as_str())
            } else {
                None
            };
            conn.execute(
                    "UPDATE assets
                     SET kind = COALESCE(?1, kind),
                         capture_at_ms = COALESCE((SELECT o.capture_at_ms FROM user_overrides o WHERE o.asset_id = assets.id), ?2),
                         capture_tz_offset_m = COALESCE(?3, capture_tz_offset_m),
                         width = COALESCE(?4, width),
                         height = COALESCE(?5, height),
                         aspect_ratio = COALESCE(?6, aspect_ratio),
                         duration_ms = COALESCE(?7, duration_ms),
                         thumb_rel_path = CASE WHEN ?8 = 1 THEN COALESCE(?9, thumb_rel_path) ELSE thumb_rel_path END,
                         thumb_ready = CASE WHEN ?8 = 1 THEN 1 ELSE thumb_ready END,
                         dhash64 = COALESCE(?12, dhash64),
                         updated_at_ms = ?10
                     WHERE id = ?11",
                    params![
                        upgraded_kind,
                        data.capture_at_ms,
                        data.capture_tz_offset_m.map(i64::from),
                        data.width.map(i64::from),
                        data.height.map(i64::from),
                        aspect_ratio,
                        duration_ms,
                        bool_to_int(data.thumb_ready),
                        data.thumb_rel_path,
                        now,
                        existing_asset_id,
                        data.dhash64,
                    ],
                )?;
        } else if duration_ms.is_some() {
            conn.execute(
                "UPDATE assets
                     SET duration_ms = COALESCE(?1, duration_ms),
                         updated_at_ms = ?2
                     WHERE id = ?3",
                params![duration_ms, now, existing_asset_id],
            )?;
        }

        persist_side_metadata(conn, &existing_asset_id, data)?;
        return Ok((existing_asset_id, replaced));
    }

    let new_file_id = uuid::Uuid::new_v4().to_string();
    let new_asset_id = data
        .asset_id_hint
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // 1. Android Motion Photo (1-file)
    if !data.is_video
        && !data.is_raw
        && !data.is_livp
        && data.embedded_video_offset.is_some()
        && data.embedded_video_length.is_some()
    {
        insert_asset_row(
            conn,
            NewAssetRow {
                asset_id: &new_asset_id,
                kind: AssetKind::MotionPhoto,
                primary_file_id: &new_file_id,
                stack_key: Some(&stack_key),
                is_favorite: false,
                data,
                duration_override: None,
                now,
            },
        )?;
        insert_asset_file_row(
            conn,
            NewAssetFileRow {
                file_id: &new_file_id,
                asset_id: &new_asset_id,
                role: FileRole::Primary,
                data,
                ext: &ext,
                cid,
                now,
            },
        )?;
        persist_side_metadata(conn, &new_asset_id, data)?;
        return Ok((new_asset_id, false));
    }

    // 2. Apple .livp Archive (1-file)
    if data.is_livp || ext == "livp" {
        insert_asset_row(
            conn,
            NewAssetRow {
                asset_id: &new_asset_id,
                kind: AssetKind::LivePhoto,
                primary_file_id: &new_file_id,
                stack_key: Some(&stack_key),
                is_favorite: false,
                data,
                duration_override: None,
                now,
            },
        )?;
        insert_asset_file_row(
            conn,
            NewAssetFileRow {
                file_id: &new_file_id,
                asset_id: &new_asset_id,
                role: FileRole::Primary,
                data,
                ext: &ext,
                cid,
                now,
            },
        )?;
        persist_side_metadata(conn, &new_asset_id, data)?;
        return Ok((new_asset_id, false));
    }

    // 3. Video file (check if pairing onto an already-ingested Live Photo still)
    if data.is_video {
        if let Some(still_asset_id) =
            find_live_still_partner_for_video(conn, data, cid, &stack_key)?
        {
            insert_asset_file_row(
                conn,
                NewAssetFileRow {
                    file_id: &new_file_id,
                    asset_id: &still_asset_id,
                    role: FileRole::LiveVideo,
                    data,
                    ext: &ext,
                    cid,
                    now,
                },
            )?;
            let dur = data
                .duration_ms
                .or_else(|| data.video_meta.as_ref().map(|v| v.duration_ms));
            conn.execute(
                "UPDATE assets
                     SET kind = 'live_photo',
                         duration_ms = COALESCE(?1, duration_ms),
                         updated_at_ms = ?2
                     WHERE id = ?3",
                params![dur, now, still_asset_id],
            )?;
            if let Some(vm) = &data.video_meta {
                upsert_video_meta(conn, &still_asset_id, vm, data.raw_probe_json.as_deref())?;
            }
            return Ok((still_asset_id, false));
        }

        insert_asset_row(
            conn,
            NewAssetRow {
                asset_id: &new_asset_id,
                kind: AssetKind::Video,
                primary_file_id: &new_file_id,
                stack_key: Some(&stack_key),
                is_favorite: false,
                data,
                duration_override: None,
                now,
            },
        )?;
        insert_asset_file_row(
            conn,
            NewAssetFileRow {
                file_id: &new_file_id,
                asset_id: &new_asset_id,
                role: FileRole::Primary,
                data,
                ext: &ext,
                cid,
                now,
            },
        )?;
        persist_side_metadata(conn, &new_asset_id, data)?;
        return Ok((new_asset_id, false));
    }

    // 4. RAW file (check if pairing with an already-ingested JPEG/HEIC companion)
    if data.is_raw {
        if let Some((comp_asset_id, comp_file_id, comp_thumb_ready)) =
            find_raw_companion_candidate(conn, &data.folder_id, &stack_key, false)?
        {
            insert_asset_file_row(
                conn,
                NewAssetFileRow {
                    file_id: &new_file_id,
                    asset_id: &comp_asset_id,
                    role: FileRole::Raw,
                    data,
                    ext: &ext,
                    cid,
                    now,
                },
            )?;
            conn.execute(
                "UPDATE asset_files
                     SET file_role = 'jpeg_companion', updated_at_ms = ?1
                     WHERE id = ?2",
                params![now, comp_file_id],
            )?;
            conn.execute(
                    "UPDATE assets
                     SET kind = 'raw_jpg_stack',
                         media_revision = media_revision + 1,
                         primary_file_id = ?1,
                         thumb_rel_path = CASE WHEN ?2 = 0 AND ?3 = 1 THEN COALESCE(?4, thumb_rel_path) ELSE thumb_rel_path END,
                         thumb_ready = CASE WHEN ?2 = 0 AND ?3 = 1 THEN 1 ELSE thumb_ready END,
                         updated_at_ms = ?5
                     WHERE id = ?6",
                    params![
                        new_file_id,
                        bool_to_int(comp_thumb_ready),
                        bool_to_int(data.thumb_ready),
                        data.thumb_rel_path,
                        now,
                        comp_asset_id,
                    ],
                )?;
            if let Some(pm) = &data.photo_meta {
                let has_pm: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM deterministic_photo_meta WHERE asset_id = ?1",
                        params![comp_asset_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if has_pm.is_none() {
                    upsert_photo_meta(conn, &comp_asset_id, pm, data.raw_exif_json.as_deref())?;
                }
            }
            return Ok((comp_asset_id, true));
        }

        insert_asset_row(
            conn,
            NewAssetRow {
                asset_id: &new_asset_id,
                kind: AssetKind::Photo,
                primary_file_id: &new_file_id,
                stack_key: Some(&stack_key),
                is_favorite: false,
                data,
                duration_override: None,
                now,
            },
        )?;
        insert_asset_file_row(
            conn,
            NewAssetFileRow {
                file_id: &new_file_id,
                asset_id: &new_asset_id,
                role: FileRole::Primary,
                data,
                ext: &ext,
                cid,
                now,
            },
        )?;
        persist_side_metadata(conn, &new_asset_id, data)?;
        return Ok((new_asset_id, false));
    }

    // 5. Still photo (check Live Photo video partner first, then RAW+JPG partner)
    if let Some(temp_video) = find_live_video_partner_for_still(conn, data, cid, &stack_key)? {
        let use_thumb_rel = if data.thumb_ready {
            data.thumb_rel_path.clone()
        } else {
            data.thumb_rel_path
                .clone()
                .or(temp_video.thumb_rel_path.clone())
        };
        let use_thumb_ready = data.thumb_ready || temp_video.thumb_ready;
        let mut merged_data = data.clone();
        merged_data.thumb_rel_path = use_thumb_rel;
        merged_data.thumb_ready = use_thumb_ready;

        insert_asset_row(
            conn,
            NewAssetRow {
                asset_id: &new_asset_id,
                kind: AssetKind::LivePhoto,
                primary_file_id: &new_file_id,
                stack_key: Some(&stack_key),
                is_favorite: temp_video.is_favorite,
                data: &merged_data,
                duration_override: temp_video.duration_ms,
                now,
            },
        )?;
        insert_asset_file_row(
            conn,
            NewAssetFileRow {
                file_id: &new_file_id,
                asset_id: &new_asset_id,
                role: FileRole::Primary,
                data,
                ext: &ext,
                cid,
                now,
            },
        )?;
        conn.execute(
            "UPDATE asset_files
                 SET asset_id = ?1, file_role = 'live_video', updated_at_ms = ?2
                 WHERE id = ?3",
            params![new_asset_id, now, temp_video.file_id],
        )?;
        merge_temp_video_into_still_asset(conn, &new_asset_id, &temp_video.asset_id)?;
        persist_side_metadata(conn, &new_asset_id, data)?;
        return Ok((new_asset_id, false));
    }

    if is_companion_still_ext(&ext) {
        if let Some((raw_asset_id, raw_file_id, _)) =
            find_raw_companion_candidate(conn, &data.folder_id, &stack_key, true)?
        {
            insert_asset_file_row(
                conn,
                NewAssetFileRow {
                    file_id: &new_file_id,
                    asset_id: &raw_asset_id,
                    role: FileRole::JpegCompanion,
                    data,
                    ext: &ext,
                    cid,
                    now,
                },
            )?;
            conn.execute(
                "UPDATE asset_files
                     SET file_role = 'raw', updated_at_ms = ?1
                     WHERE id = ?2",
                params![now, raw_file_id],
            )?;
            // The RAW may already be open, cached or indexed. From this
            // point the companion supplies the preview, geometry and faces.
            // Reuse matching manual choices on the next pass.
            forget_vision_results(conn, &raw_asset_id, now)?;
            let aspect_ratio = compute_aspect_ratio(data.width, data.height);
            conn.execute(
                    "UPDATE assets
                     SET kind = 'raw_jpg_stack',
                         primary_file_id = ?1,
                         width = COALESCE(?2, width),
                         height = COALESCE(?3, height),
                         aspect_ratio = COALESCE(?4, aspect_ratio),
                         thumb_rel_path = CASE WHEN ?5 = 1 THEN COALESCE(?6, thumb_rel_path) ELSE thumb_rel_path END,
                         thumb_ready = CASE WHEN ?5 = 1 THEN 1 ELSE thumb_ready END,
                         dhash64 = ?9,
                         capture_at_ms = ?10,
                         capture_tz_offset_m = ?11,
                         updated_at_ms = ?7
                     WHERE id = ?8",
                    params![
                        raw_file_id,
                        data.width.map(i64::from),
                        data.height.map(i64::from),
                        aspect_ratio,
                        bool_to_int(data.thumb_ready),
                        data.thumb_rel_path,
                        now,
                        raw_asset_id,
                        data.dhash64,
                        data.capture_at_ms,
                        data.capture_tz_offset_m,
                    ],
                )?;
            if data.photo_meta.is_some() {
                conn.execute(
                    "DELETE FROM deterministic_photo_meta WHERE asset_id=?1",
                    [&raw_asset_id],
                )?;
            }
            persist_side_metadata(conn, &raw_asset_id, data)?;
            return Ok((raw_asset_id, true));
        }
    }

    // Standalone still photo
    insert_asset_row(
        conn,
        NewAssetRow {
            asset_id: &new_asset_id,
            kind: AssetKind::Photo,
            primary_file_id: &new_file_id,
            stack_key: Some(&stack_key),
            is_favorite: false,
            data,
            duration_override: None,
            now,
        },
    )?;
    insert_asset_file_row(
        conn,
        NewAssetFileRow {
            file_id: &new_file_id,
            asset_id: &new_asset_id,
            role: FileRole::Primary,
            data,
            ext: &ext,
            cid,
            now,
        },
    )?;
    persist_side_metadata(conn, &new_asset_id, data)?;
    Ok((new_asset_id, false))
}

/// Removes missing `asset_files` rows in `folder_id`, downgrading split stacks or deleting
/// orphaned assets whose files all vanished.
pub fn cleanup_missing_files(conn: &Connection, folder_id: &str, now_ms: i64) -> DbResult<usize> {
    cleanup_missing_files_before(conn, folder_id, i64::MAX, now_ms)
}

/// Like [`cleanup_missing_files`], but only for files marked missing at or before
/// `missing_before_ms`; newer ones are kept a while so a move into another library folder can
/// still be relinked (keeping favourites, albums and faces).
pub fn cleanup_missing_files_before(
    conn: &Connection,
    folder_id: &str,
    missing_before_ms: i64,
    now_ms: i64,
) -> DbResult<usize> {
    cleanup_missing_files_matching(conn, folder_id, missing_before_ms, None, now_ms)
}

/// [`cleanup_missing_files_before`], limited to the file `only_file_id` when given.
pub fn cleanup_missing_files_matching(
    conn: &Connection,
    folder_id: &str,
    missing_before_ms: i64,
    only_file_id: Option<&str>,
    now_ms: i64,
) -> DbResult<usize> {
    Ok(
        cleanup_missing_with_changes(conn, folder_id, missing_before_ms, only_file_id, now_ms)?
            .removed,
    )
}

/// Discard only these detached outputs after the write commits. For a
/// surviving file that has become the display source, its pending scan is
/// also recorded on disk so the next walk can recover after a shutdown.
#[derive(Default)]
pub struct MissingFileCleanup {
    pub removed: usize,
    pub obsolete_thumbnails: Vec<String>,
    pub obsolete_cache: Vec<truongphoto_core::LruCacheEntry>,
    pub new_sources: Vec<String>,
    pub refresh: HashMap<String, Vec<String>>,
}

pub fn cleanup_missing_with_changes(
    conn: &Connection,
    folder_id: &str,
    missing_before_ms: i64,
    only_file_id: Option<&str>,
    now_ms: i64,
) -> DbResult<MissingFileCleanup> {
    with_savepoint(conn, "cleanup_missing_files", || {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT asset_id
             FROM asset_files
             WHERE folder_id = ?1 AND is_missing = 1 AND updated_at_ms <= ?2
               AND (?3 IS NULL OR id = ?3)",
        )?;
        let affected_assets: Vec<String> = stmt
            .query_map(params![folder_id, missing_before_ms, only_file_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut changes = MissingFileCleanup::default();
        if affected_assets.is_empty() {
            return Ok(changes);
        }

        changes.removed = conn.execute(
            "DELETE FROM asset_files WHERE folder_id = ?1 AND is_missing = 1 AND updated_at_ms <= ?2
               AND (?3 IS NULL OR id = ?3)",
            params![folder_id, missing_before_ms, only_file_id],
        )?;

        for asset_id in affected_assets {
            let mut rem_stmt = conn.prepare(
                "SELECT id, file_role, extension
                 FROM asset_files
                 WHERE asset_id = ?1
                 ORDER BY created_at_ms ASC, id ASC",
            )?;
            let remaining: Vec<(String, String, String)> = rem_stmt
                .query_map(params![asset_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(rem_stmt);

            if remaining.is_empty() {
                conn.execute("DELETE FROM assets WHERE id = ?1", params![asset_id])?;
                continue;
            }

            if remaining.len() == 1 {
                let (rem_file_id, rem_role, rem_ext) = &remaining[0];
                let current_kind: Option<String> = conn
                    .query_row(
                        "SELECT kind FROM assets WHERE id = ?1",
                        params![asset_id],
                        |row| row.get(0),
                    )
                    .optional()?;

                let live = current_kind.as_deref() == Some("live_photo")
                    && !rem_ext.eq_ignore_ascii_case("livp");
                if live || current_kind.as_deref() == Some("raw_jpg_stack") {
                    let video = live && rem_role == FileRole::LiveVideo.as_str();
                    let new_source = video || rem_role == FileRole::Raw.as_str();
                    let (folder, path, missing) = conn.query_row(
                        "UPDATE asset_files SET file_role='primary',
                           rescan_required=CASE WHEN ?3 THEN 1 ELSE rescan_required END,
                           updated_at_ms=CASE WHEN is_missing=1 THEN updated_at_ms ELSE ?1 END
                         WHERE id=?2 RETURNING folder_id,rel_path,is_missing",
                        params![now_ms, rem_file_id, new_source],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, bool>(2)?,
                            ))
                        },
                    )?;
                    // Even when the cover stays the same, a cached RAW
                    // conversion or movie is no longer valid for this item.
                    changes.obsolete_cache.extend(
                        crate::repo::cache::remove_cache_entries_for_asset(conn, &asset_id)?,
                    );
                    if new_source {
                        let old_thumb: Option<String> = conn.query_row(
                            "SELECT thumb_rel_path FROM assets WHERE id=?1",
                            [&asset_id],
                            |row| row.get(0),
                        )?;
                        changes.obsolete_thumbnails.extend(old_thumb);
                        forget_vision_results(conn, &asset_id, now_ms)?;
                        conn.execute(
                            "DELETE FROM deterministic_photo_meta WHERE asset_id=?1",
                            [&asset_id],
                        )?;
                        conn.execute(
                            "UPDATE assets SET width=NULL,height=NULL,aspect_ratio=NULL,capture_tz_offset_m=NULL,
                               capture_at_ms=COALESCE(
                                 (SELECT capture_at_ms FROM user_overrides WHERE asset_id=?1),
                                 (SELECT taken_at_ms FROM deterministic_video_meta WHERE asset_id=?1),
                                 (SELECT mtime_ms FROM asset_files WHERE id=?2))
                             WHERE id=?1", params![asset_id,rem_file_id])?;
                        changes.new_sources.push(asset_id.clone());
                        if !missing {
                            changes.refresh.entry(folder).or_default().push(path);
                        }
                    } else {
                        conn.execute(
                            "UPDATE assets SET media_revision=media_revision+1 WHERE id=?1",
                            [&asset_id],
                        )?;
                    }
                    if live && !video {
                        conn.execute(
                            "DELETE FROM deterministic_video_meta WHERE asset_id=?1",
                            [&asset_id],
                        )?;
                    }
                    conn.execute(
                        "UPDATE assets SET kind=CASE WHEN ?4 THEN 'video' ELSE 'photo' END,
                           primary_file_id=?1, duration_ms=CASE WHEN ?4 THEN duration_ms END, updated_at_ms=?2
                         WHERE id=?3", params![rem_file_id,now_ms,asset_id,video])?;
                    crate::repo::map::sync_asset_geo(conn, &asset_id)?;
                    crate::repo::stacks::reconcile_stacks_for_asset(conn, &asset_id)?;
                } else {
                    conn.execute(
                        "UPDATE assets SET primary_file_id = COALESCE(primary_file_id, ?1),
                             updated_at_ms = ?2 WHERE id = ?3",
                        params![rem_file_id, now_ms, asset_id],
                    )?;
                }
            }
        }

        Ok(changes)
    })
}

pub fn media_revision(conn: &Connection, id: &str) -> DbResult<i64> {
    Ok(conn
        .prepare_cached("SELECT media_revision FROM assets WHERE id=?1")?
        .query_row([id], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}
