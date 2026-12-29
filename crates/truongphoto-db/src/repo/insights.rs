//! Library insights: duplicate finder, "On this day" memories, and People merge suggestions.

use crate::error::DbResult;
use crate::repo::assets::{build_asset_list_filter, row_to_asset_summary, AssetListQuery};
use rusqlite::{params, params_from_iter, types::Value, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use truongphoto_core::models::{AssetSummary, OnThisDayYear};
use truongphoto_core::rbac::RbacScope;

/// Near-identical photos must differ in at most this many of the 64 dHash bits.
pub const NEAR_DUPLICATE_MAX_BITS: u32 = 5;
/// Near-identical (not bit-identical) photos must be taken within this window: burst shots and
/// re-saved copies keep their capture time, while unrelated low-detail photos (night skies,
/// plain walls) often share a similar fingerprint across days.
pub const NEAR_DUPLICATE_WINDOW_MS: i64 = 15 * 60 * 1000;
/// A fingerprint shared by more photos than this is a low-detail pattern, not one photo.
const DEGENERATE_HASH_MIN_COUNT: usize = 13;
/// When AI image embeddings are available, fingerprint matches must also look alike to the
/// model (filters out unrelated low-detail shots such as night skies or plain walls).
pub const VISUAL_CONFIRM_MIN_SIMILARITY: f32 = 0.88;
/// Without AI embeddings to confirm them, identical fingerprints must be taken within a day of
/// each other (copies keep their capture time; unrelated low-detail shots rarely share a day).
pub const IDENTICAL_WITHOUT_AI_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Photos taken within [`VISUAL_MATCH_WINDOW_MS`] whose embeddings are at least this similar are
/// duplicates even when their fingerprints differ (crops, edits, exposure brackets).
pub const VISUAL_MATCH_MIN_SIMILARITY: f32 = 0.98;
pub const VISUAL_MATCH_WINDOW_MS: i64 = 60 * 1000;

/// A timeline tile with its visual fingerprint, for duplicate detection.
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateCandidate {
    pub id: String,
    pub vector_id: Option<u32>,
    pub dhash64: i64,
    pub capture_at_ms: i64,
    pub stack_group_id: Option<String>,
    /// Focus/detail score of the thumbnail, when computed.
    pub sharpness: Option<f32>,
}

/// Lists visible photo tiles (stacks collapsed to their cover) that have a fingerprint.
pub fn list_duplicate_candidates(
    conn: &Connection,
    scope: &RbacScope,
) -> DbResult<Vec<DuplicateCandidate>> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(Vec::new());
    };
    let sql = format!(
        "SELECT a.id, a.dhash64, a.capture_at_ms, a.stack_group_id, a.sharpness,
             (SELECT vector_id FROM vision_embeddings WHERE asset_id=a.id AND timestamp_ms=0
                AND model_tier=(SELECT active_vision_tier FROM ai_index_state WHERE id=1))
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
           AND a.dhash64 IS NOT NULL
           AND a.kind != 'video'"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok(DuplicateCandidate {
            id: row.get(0)?,
            vector_id: row.get(5)?,
            dhash64: row.get(1)?,
            capture_at_ms: row.get(2)?,
            stack_group_id: row.get(3)?,
            sharpness: row.get::<_, Option<f64>>(4)?.map(|v| v as f32),
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn ordered_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Pairs of assets the user marked as "not duplicates".
pub fn list_duplicate_dismissals(conn: &Connection) -> DbResult<HashSet<(String, String)>> {
    let mut stmt = conn.prepare("SELECT asset_a, asset_b FROM duplicate_dismissals")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

/// Remembers that none of `asset_ids` are duplicates of each other.
pub fn dismiss_duplicates(conn: &Connection, asset_ids: &[String], now_ms: i64) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO duplicate_dismissals (asset_a, asset_b, created_at_ms)
         VALUES (?1, ?2, ?3)",
    )?;
    for (i, a) in asset_ids.iter().enumerate() {
        for b in &asset_ids[i + 1..] {
            if a != b {
                let (x, y) = ordered_pair(a, b);
                stmt.execute(params![x, y, now_ms])?;
            }
        }
    }
    Ok(())
}

/// Groups candidates that look the same: identical fingerprints (any time when AI confirms them,
/// otherwise within [`IDENTICAL_WITHOUT_AI_WINDOW_MS`]), or fingerprints
/// within [`NEAR_DUPLICATE_MAX_BITS`] taken within [`NEAR_DUPLICATE_WINDOW_MS`]. When
/// `similarity(a, b)` (AI embedding cosine) is known, fingerprint matches must also reach
/// [`VISUAL_CONFIRM_MIN_SIMILARITY`], and photos within [`VISUAL_MATCH_WINDOW_MS`] reaching
/// [`VISUAL_MATCH_MIN_SIMILARITY`] link even with different fingerprints. Versions in the same
/// stack and dismissed pairs never link. Returns `(member indices, identical)` with members
/// newest first and groups ordered by their newest photo.
pub fn group_duplicates(
    candidates: &[DuplicateCandidate],
    dismissed: &HashSet<(String, String)>,
    similarity: &dyn Fn(usize, usize) -> Option<f32>,
) -> Vec<(Vec<usize>, bool)> {
    try_group_duplicates(candidates, dismissed, |a, b| {
        Ok::<_, std::convert::Infallible>(similarity(a, b))
    })
    .expect("infallible comparison")
}

/// A disk error must not silently broaden the set of suggested duplicates.
pub fn try_group_duplicates<E>(
    candidates: &[DuplicateCandidate],
    dismissed: &HashSet<(String, String)>,
    mut similarity: impl FnMut(usize, usize) -> Result<Option<f32>, E>,
) -> Result<Vec<(Vec<usize>, bool)>, E> {
    let mut hash_counts: HashMap<i64, usize> = HashMap::new();
    for c in candidates {
        *hash_counts.entry(c.dhash64).or_insert(0) += 1;
    }
    let usable = |c: &DuplicateCandidate| {
        let bits = (c.dhash64 as u64).count_ones();
        (4..=60).contains(&bits) && hash_counts[&c.dhash64] < DEGENERATE_HASH_MIN_COUNT
    };

    let mut order: Vec<usize> = (0..candidates.len())
        .filter(|&i| usable(&candidates[i]))
        .collect();
    order.sort_unstable_by(|&a, &b| {
        candidates[a]
            .capture_at_ms
            .cmp(&candidates[b].capture_at_ms)
            .then_with(|| candidates[a].id.cmp(&candidates[b].id))
    });

    let mut parent: Vec<usize> = (0..candidates.len()).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let rejected: HashSet<(&str, &str)> = dismissed
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let linkable = |a: &DuplicateCandidate, b: &DuplicateCandidate| {
        if a.stack_group_id.is_some() && a.stack_group_id == b.stack_group_id {
            return false;
        }
        if rejected.is_empty() {
            return true;
        }
        let pair = if a.id <= b.id {
            (a.id.as_str(), b.id.as_str())
        } else {
            (b.id.as_str(), a.id.as_str())
        };
        !rejected.contains(&pair)
    };
    // Only matched groups need a member list. A bridge photo cannot bring
    // a dismissed pair or two versions from the same stack back together.
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut union = |parent: &mut [usize], a: usize, b: usize| {
        let (mut ra, mut rb) = (find(parent, a), find(parent, b));
        if ra == rb {
            return;
        }
        let left = groups
            .get(&ra)
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&ra));
        let right = groups
            .get(&rb)
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&rb));
        if left.iter().any(|&x| {
            right
                .iter()
                .any(|&y| !linkable(&candidates[x], &candidates[y]))
        }) {
            return;
        }
        if left.len() < right.len() {
            std::mem::swap(&mut ra, &mut rb);
        }
        parent[rb] = ra;
        let moved = groups.remove(&rb);
        let target = groups.entry(ra).or_insert_with(|| vec![ra]);
        if let Some(rows) = moved {
            target.extend(rows);
        } else {
            target.push(rb);
        }
    };

    // Identical fingerprints: confirmed by AI at any time, otherwise taken within a day.
    let mut by_hash: HashMap<i64, Vec<usize>> = HashMap::new();
    for &i in &order {
        by_hash.entry(candidates[i].dhash64).or_default().push(i);
    }
    for members in by_hash.values().filter(|m| m.len() > 1) {
        for (k, &a) in members.iter().enumerate() {
            for &b in &members[k + 1..] {
                let (ca, cb) = (&candidates[a], &candidates[b]);
                if !linkable(ca, cb) || find(&mut parent, a) == find(&mut parent, b) {
                    continue;
                }
                let same_photo = match similarity(a, b)? {
                    Some(s) => s >= VISUAL_CONFIRM_MIN_SIMILARITY,
                    None => {
                        ca.capture_at_ms.abs_diff(cb.capture_at_ms)
                            <= IDENTICAL_WITHOUT_AI_WINDOW_MS as u64
                    }
                };
                if same_photo {
                    union(&mut parent, a, b);
                }
            }
        }
    }
    for (k, &a) in order.iter().enumerate() {
        let ca = &candidates[a];
        for &b in &order[k + 1..] {
            let cb = &candidates[b];
            let elapsed = cb.capture_at_ms.saturating_sub(ca.capture_at_ms);
            if elapsed > NEAR_DUPLICATE_WINDOW_MS {
                break;
            }
            // Identical hashes have already been checked. Avoid allocating IDs
            // and reading vectors just to reject a pair outside the time window.
            let dist = (ca.dhash64 ^ cb.dhash64).count_ones();
            let near = dist <= NEAR_DUPLICATE_MAX_BITS;
            if dist == 0
                || (!near && elapsed > VISUAL_MATCH_WINDOW_MS)
                || !linkable(ca, cb)
                || find(&mut parent, a) == find(&mut parent, b)
            {
                continue;
            }
            let same_photo = match similarity(a, b)? {
                Some(s) if near => s >= VISUAL_CONFIRM_MIN_SIMILARITY,
                Some(s) => s >= VISUAL_MATCH_MIN_SIMILARITY,
                None => near,
            };
            if same_photo {
                union(&mut parent, a, b);
            }
        }
    }

    let mut out: Vec<(Vec<usize>, bool)> = groups
        .into_values()
        .filter(|m| m.len() > 1)
        .map(|mut m| {
            m.sort_by(|&a, &b| {
                candidates[b]
                    .capture_at_ms
                    .cmp(&candidates[a].capture_at_ms)
                    .then_with(|| candidates[b].id.cmp(&candidates[a].id))
            });
            let first = candidates[m[0]].dhash64;
            let identical = m.iter().all(|&i| candidates[i].dhash64 == first);
            (m, identical)
        })
        .collect();
    out.sort_by(|a, b| {
        candidates[b.0[0]]
            .capture_at_ms
            .cmp(&candidates[a.0[0]].capture_at_ms)
            .then_with(|| candidates[b.0[0]].id.cmp(&candidates[a.0[0]].id))
    });
    Ok(out)
}

/// Count the whole anniversary but only read full metadata and stack details
/// for the page of photos we actually return. Ingest and date edits keep
/// `assets.capture_at_ms` synchronized with the effective date used by the timeline.
pub fn list_on_this_day(
    conn: &Connection,
    scope: &RbacScope,
    month: u32,
    day: u32,
    before_year: i32,
    items_per_year: usize,
) -> DbResult<Vec<OnThisDayYear>> {
    use chrono::{Datelike, NaiveDate};
    const DAY: i64 = 86_400_000;
    let snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let conn = snapshot.as_deref().unwrap_or(conn);
    let mut folders = Vec::new();
    let scope_sql = crate::rbac_sql::folder_clause("a", scope, &mut folders);
    let visible = format!("a.deleted_at_ms IS NULL AND a.is_hidden=0 AND {scope_sql}");
    // Two index seeks cover both bounds. Pad by one day because an
    // offset can move the first or last UTC capture across New Year's midnight.
    let bounds = format!(
        "SELECT (SELECT a.capture_at_ms FROM assets a WHERE {visible} ORDER BY a.capture_at_ms LIMIT 1),
                (SELECT a.capture_at_ms FROM assets a WHERE {visible} ORDER BY a.capture_at_ms DESC LIMIT 1)"
    );
    let (Some(first), Some(last)) = conn.query_row(&bounds, params_from_iter(&folders), |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
    })?
    else {
        return Ok(Vec::new());
    };
    let first_year = chrono::DateTime::from_timestamp_millis(first.saturating_sub(DAY))
        .map_or(-4713, |d| d.year().max(-4713));
    let last_year = chrono::DateTime::from_timestamp_millis(last.saturating_add(DAY))
        .map_or(9999, |d| d.year().min(9999))
        .min(before_year.saturating_sub(1));
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut args, filter)) = build_asset_list_filter(scope, &query)? else {
        return Ok(Vec::new());
    };
    let joins = if matches!(scope, RbacScope::AdminAll) {
        ""
    } else {
        // Restricted viewers need to elect a visible cover for each stack.
        "LEFT JOIN deterministic_photo_meta p ON p.asset_id=a.id
         LEFT JOIN asset_files af ON af.id=a.primary_file_id"
    };
    let lo = args.len() + 1;
    let hi = lo + 1;
    args.extend([Value::Null, Value::Null]);
    // The first pair of comparisons uses the capture index. Only this short
    // window needs an exact check against the photo's own time zone.
    let sql = format!(
        "SELECT a.id FROM assets a {joins}
         WHERE {filter}
           AND a.capture_at_ms >= ?{lo} - {DAY} AND a.capture_at_ms < ?{hi} + {DAY}
           AND a.capture_at_ms + COALESCE(a.capture_tz_offset_m,0)*60000 >= ?{lo}
           AND a.capture_at_ms + COALESCE(a.capture_tz_offset_m,0)*60000 < ?{hi}
         ORDER BY a.capture_at_ms DESC,a.id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let include_leap_day =
        month == 2 && day == 28 && NaiveDate::from_ymd_opt(before_year, 2, 29).is_none();
    let mut years = Vec::new();
    for year in (first_year..=last_year).rev() {
        let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
            continue;
        };
        let Some(midnight) = date.and_hms_opt(0, 0, 0) else {
            continue;
        };
        let start = midnight.and_utc().timestamp_millis();
        let days = if include_leap_day && NaiveDate::from_ymd_opt(year, 2, 29).is_some() {
            2
        } else {
            1
        };
        args[lo - 1] = Value::Integer(start);
        args[hi - 1] = Value::Integer(start + days * DAY);
        let mut rows = stmt.query(params_from_iter(&args))?;
        let mut total = 0;
        let mut ids = Vec::<String>::new();
        while let Some(row) = rows.next()? {
            total += 1;
            if ids.len() < items_per_year {
                ids.push(row.get(0)?);
            }
        }
        if total == 0 {
            continue;
        }
        let mut map = crate::repo::search::load_asset_summaries_by_ids(conn, scope, &ids)?;
        let mut items: Vec<_> = ids.iter().filter_map(|id| map.remove(id)).collect();
        crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut items)?;
        years.push(OnThisDayYear {
            year,
            years_ago: before_year.saturating_sub(year),
            total,
            items,
        });
    }
    Ok(years)
}

/// A visible timeline tile reduced to what trips and year-in-review need.
#[derive(Debug, Clone, PartialEq)]
pub struct TileMoment {
    pub id: String,
    /// Effective capture time (override, EXIF, file time) in epoch ms.
    pub capture_at_ms: i64,
    /// Capture time shifted to the photo's own recorded time zone (for local dates).
    pub local_ms: i64,
    pub rel_path: Option<String>,
    pub is_video: bool,
    pub is_favorite: bool,
    pub sharpness: Option<f32>,
    pub camera_model: Option<String>,
    pub geo_city: Option<String>,
    pub geo_country: Option<String>,
}

/// Stream in the same indexed order as the timeline. Ingest and edits maintain
/// the effective capture time on the asset, including photo and video overrides.
pub fn visit_tile_moments(
    conn: &Connection,
    scope: &RbacScope,
    mut visit: impl FnMut(TileMoment),
) -> DbResult<()> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(());
    };
    let sql = format!(
        "SELECT a.id,
                a.capture_at_ms,
                COALESCE(a.capture_tz_offset_m, 0),
                af.rel_path,
                a.kind='video',
                a.is_favorite,
                a.sharpness,
                p.camera_model,
                COALESCE(o.geo_city, p.geo_city, v.geo_city),
                COALESCE(o.geo_country, p.geo_country, v.geo_country)
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
         ORDER BY a.capture_at_ms, a.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        let capture_at_ms: i64 = row.get(1)?;
        let offset_m: i64 = row.get(2)?;
        Ok(TileMoment {
            id: row.get(0)?,
            capture_at_ms,
            local_ms: capture_at_ms.saturating_add(offset_m.saturating_mul(60_000)),
            rel_path: row.get(3)?,
            is_video: row.get(4)?,
            is_favorite: row.get::<_, i64>(5)? != 0,
            sharpness: row.get::<_, Option<f64>>(6)?.map(|v| v as f32),
            camera_model: row.get(7)?,
            geo_city: row.get(8)?,
            geo_country: row.get(9)?,
        })
    })?;
    for row in rows {
        visit(row?);
    }
    Ok(())
}

/// Visible tiles (stacks collapsed) captured between `start_ms` and `end_ms` inclusive, newest
/// first, at most `limit`.
pub fn list_tiles_in_range(
    conn: &Connection,
    scope: &RbacScope,
    start_ms: i64,
    end_ms: i64,
    limit: usize,
) -> DbResult<Vec<AssetSummary>> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(Vec::new());
    };
    let start_idx = params.len() + 1;
    params.push(Value::Integer(start_ms));
    let end_idx = params.len() + 1;
    params.push(Value::Integer(end_ms));
    let limit_idx = params.len() + 1;
    params.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let sql = format!(
        "SELECT {cols}
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
           AND a.capture_at_ms BETWEEN ?{start_idx} AND ?{end_idx}
         ORDER BY a.capture_at_ms DESC, a.id DESC
         LIMIT ?{limit_idx}",
        cols = crate::repo::assets::ASSET_SUMMARY_JOIN_COLUMNS,
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut items = stmt
        .query_map(params_from_iter(params), row_to_asset_summary)?
        .collect::<Result<Vec<_>, _>>()?;
    crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut items)?;
    Ok(items)
}

/// Most photographed visible people by the photo's local year. Return only
/// the leading IDs per year, then hydrate just the selected year's profiles.
pub type YearLeaders = BTreeMap<i32, Vec<(String, u64)>>;

pub fn people_by_local_year(
    conn: &Connection,
    scope: &RbacScope,
    limit: usize,
) -> DbResult<YearLeaders> {
    let mut params = vec![Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX))];
    let rbac_clause = crate::rbac_sql::folder_clause("a", scope, &mut params);
    // Floating-point seconds preserve pre-1970 dates right up to midnight.
    let sql = format!(
        "WITH counts AS (
            SELECT f.person_id,
                   CAST(strftime('%Y', (a.capture_at_ms + COALESCE(a.capture_tz_offset_m, 0) * 60000)
                        / 1000.0, 'unixepoch') AS INTEGER) AS yr,
                   COUNT(DISTINCT f.asset_id) AS n
            FROM faces f
            JOIN assets a ON a.id = f.asset_id
            JOIN people pe ON pe.id = f.person_id
            WHERE f.person_id IS NOT NULL AND f.ignored = 0 AND pe.is_hidden = 0
              AND a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {rbac_clause}
            GROUP BY f.person_id, yr
         ), ranked AS (
            SELECT *, ROW_NUMBER() OVER (PARTITION BY yr ORDER BY n DESC, person_id) AS pos
            FROM counts WHERE yr IS NOT NULL
         )
         SELECT yr,person_id,n FROM ranked WHERE pos <= ?1 ORDER BY yr,pos"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut out = YearLeaders::new();
    while let Some(row) = rows.next()? {
        let count: i64 = row.get(2)?;
        out.entry(row.get(0)?)
            .or_default()
            .push((row.get(1)?, u64::try_from(count).unwrap_or(0)));
    }
    Ok(out)
}

/// Visible photo tiles (stacks collapsed, videos excluded) whose sharpness is below
/// `max_sharpness`, blurriest first, skipping ones the user chose to keep.
pub fn list_blurry_photos(
    conn: &Connection,
    scope: &RbacScope,
    max_sharpness: f32,
    limit: usize,
) -> DbResult<Vec<(AssetSummary, f32)>> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(Vec::new());
    };
    let max_idx = params.len() + 1;
    params.push(Value::Real(f64::from(max_sharpness)));
    let limit_idx = params.len() + 1;
    params.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let sql = format!(
        "SELECT {cols}, a.sharpness
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
           AND a.kind != 'video'
           AND a.sharpness IS NOT NULL
           AND a.sharpness < ?{max_idx}
           AND NOT EXISTS (SELECT 1 FROM blurry_dismissals bd WHERE bd.asset_id = a.id)
         ORDER BY a.sharpness ASC, a.id ASC
         LIMIT ?{limit_idx}",
        cols = crate::repo::assets::ASSET_SUMMARY_JOIN_COLUMNS,
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        let summary = row_to_asset_summary(row)?;
        let sharpness: f64 = row.get(21)?;
        Ok((summary, sharpness as f32))
    })?;
    let out = rows.collect::<Result<Vec<_>, _>>()?;
    let (mut items, scores): (Vec<_>, Vec<_>) = out.into_iter().unzip();
    crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut items)?;
    Ok(items.into_iter().zip(scores).collect())
}

/// Remembers that the user wants to keep these "possibly blurry" photos.
pub fn keep_blurry_photos(conn: &Connection, asset_ids: &[String], now_ms: i64) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO blurry_dismissals (asset_id, created_at_ms) VALUES (?1, ?2)",
    )?;
    for id in asset_ids {
        stmt.execute(params![id, now_ms])?;
    }
    Ok(())
}

/// A saved search shown as a self-updating album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartAlbumRow {
    pub id: String,
    pub title: String,
    pub request_json: String,
    pub created_at_ms: i64,
}

/// Smart albums owned by `user_id`, newest first.
pub fn list_smart_albums(conn: &Connection, user_id: &str) -> DbResult<Vec<SmartAlbumRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, request_json, created_at_ms FROM smart_albums
         WHERE owner_user_id = ?1 ORDER BY created_at_ms DESC",
    )?;
    let rows = stmt.query_map(params![user_id], |row| {
        Ok(SmartAlbumRow {
            id: row.get(0)?,
            title: row.get(1)?,
            request_json: row.get(2)?,
            created_at_ms: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Saves a smart album for `user_id`.
pub fn create_smart_album(
    conn: &Connection,
    user_id: &str,
    title: &str,
    request_json: &str,
    now_ms: i64,
) -> DbResult<SmartAlbumRow> {
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO smart_albums (id, owner_user_id, title, request_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, user_id, title, request_json, now_ms],
    )?;
    Ok(SmartAlbumRow {
        id,
        title: title.to_string(),
        request_json: request_json.to_string(),
        created_at_ms: now_ms,
    })
}

/// Deletes `user_id`'s smart album `id`; returns whether it existed.
pub fn delete_smart_album(conn: &Connection, user_id: &str, id: &str) -> DbResult<bool> {
    Ok(conn.execute(
        "DELETE FROM smart_albums WHERE id = ?1 AND owner_user_id = ?2",
        params![id, user_id],
    )? > 0)
}

/// Up to `limit` visible tiles worth having a ready-made preview for: favourites first, then
/// the newest photos.
pub fn list_preview_prewarm_candidates(
    conn: &Connection,
    limit: usize,
) -> DbResult<Vec<(String, i64)>> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut params, where_sql)) = build_asset_list_filter(&RbacScope::AdminAll, &query)?
    else {
        return Ok(Vec::new());
    };
    let limit_idx = params.len() + 1;
    params.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let sql = format!(
        "SELECT a.id,a.media_revision
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
         ORDER BY a.is_favorite DESC, a.capture_at_ms DESC, a.id DESC
         LIMIT ?{limit_idx}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok((row.get::<_, String>(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// `(asset_id, stack_group_id)` of every visible timeline tile (stacks collapsed to their cover).
pub fn visible_photo_vectors(
    conn: &Connection,
    scope: &RbacScope,
    tier: truongphoto_core::AiTier,
    exclude: &str,
    own_group: Option<&str>,
) -> DbResult<roaring::RoaringBitmap> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(roaring::RoaringBitmap::new());
    };
    let n = params.len() + 1;
    params.push(tier.as_str().to_string().into());
    params.push(exclude.to_string().into());
    params.push(own_group.map_or(rusqlite::types::Value::Null, |g| g.to_string().into()));
    let sql=format!(
        "SELECT ve.vector_id FROM assets a
         JOIN vision_embeddings ve ON ve.asset_id=a.id AND ve.timestamp_ms=0 AND ve.model_tier=?{n}
         LEFT JOIN deterministic_photo_meta p ON p.asset_id=a.id
         LEFT JOIN asset_files af ON af.id=a.primary_file_id
         WHERE {where_sql} AND a.id!=?{} AND (a.stack_group_id IS NULL OR a.stack_group_id IS NOT ?{})",n+1,n+2);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |r| r.get::<_, u32>(0))?;
    Ok(rows.collect::<Result<roaring::RoaringBitmap, _>>()?)
}

/// A pause in shooting longer than this ends a trip or event (overnight breaks stay inside).
pub const EVENT_GAP_MS: i64 = 30 * 60 * 60 * 1000;
/// Events need at least this many photos to be listed.
pub const EVENT_MIN_PHOTOS: usize = 30;

fn is_generic_folder(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return true;
    }
    const GENERIC: &[&str] = &[
        "jpeg",
        "jpg",
        "raw",
        "raws",
        "cr3",
        "cr2",
        "dng",
        "heic",
        "edited",
        "edited photos",
        "edits",
        "export",
        "exports",
        "photo dump",
        "photos",
        "pictures",
        "dcim",
        "camera",
        "camera roll",
        "videos",
        "video",
        "selects",
        "all photos",
        "originals",
    ];
    if GENERIC.contains(&n.as_str()) {
        return true;
    }
    // Years ("2026"), bare dates ("10-18", "2026-10-18") and "Day 3 - ..." sub-folders.
    let digits_only = n
        .chars()
        .all(|c| c.is_ascii_digit() || c == '-' || c == '_' || c == ' ');
    digits_only
        || (n.starts_with("day ") && n[4..].chars().next().is_some_and(|c| c.is_ascii_digit()))
        || n.starts_with("100canon")
        || n.starts_with("dcim")
}

/// Deepest non-generic parent for an event (e.g. Prague 2026 in
/// `Prague 2026/Day 7 - Last Day/JPEG/x.jpg`).
pub fn event_folder(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\'])
        .skip(1)
        .find(|s| !is_generic_folder(s))
}

/// The Map tab follows the same active, geotagged items and folders as
/// the map itself. An empty map only needs a single indexed existence check.
pub fn library_has_locations(conn: &Connection, scope: &RbacScope) -> DbResult<bool> {
    let mut params = Vec::new();
    let folders = crate::rbac_sql::folder_clause("g", scope, &mut params);
    let sql = format!("SELECT EXISTS(SELECT 1 FROM asset_geo_index g WHERE {folders})");
    Ok(conn.query_row(&sql, params_from_iter(params), |row| row.get(0))?)
}

/// Decisions to respect in both merge suggestions and automatic grouping.
pub fn list_person_merge_dismissals(conn: &Connection) -> DbResult<HashSet<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT person_a, person_b FROM person_merge_dismissals
        UNION ALL SELECT person_a, person_b FROM people_auto_exclusions",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

/// Remembers that `person_a` and `person_b` are different people.
pub fn dismiss_person_merge(
    conn: &Connection,
    person_a: &str,
    person_b: &str,
    now_ms: i64,
) -> DbResult<()> {
    let (a, b) = ordered_pair(person_a, person_b);
    conn.execute(
        "INSERT OR IGNORE INTO person_merge_dismissals (person_a, person_b, created_at_ms)
         VALUES (?1, ?2, ?3)",
        params![a, b, now_ms],
    )?;
    Ok(())
}

/// Whether `(a, b)` (in either order) is in a dismissal set built by this module.
pub fn is_dismissed_pair(dismissed: &HashSet<(String, String)>, a: &str, b: &str) -> bool {
    dismissed.contains(&ordered_pair(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str, hash: i64, minute: i64, group: Option<&str>) -> DuplicateCandidate {
        DuplicateCandidate {
            id: id.to_string(),
            vector_id: None,
            dhash64: hash,
            capture_at_ms: minute * 60_000,
            stack_group_id: group.map(str::to_string),
            sharpness: None,
        }
    }

    fn no_similarity(_: usize, _: usize) -> Option<f32> {
        None
    }

    #[test]
    fn groups_identical_and_nearby_near_identical_photos() {
        let base: i64 = 0x5a58_79b4_b0b0_342c;
        let near = base ^ 0b111; // 3 bits apart
        let candidates = vec![
            cand("a", base, 0, None),
            cand("b", near, 2, None), // burst: near + close in time
            cand("c", base ^ 0b1111, 60 * 24 * 30, None), // near but a month later: not linked
            cand("d", base, 60 * 24 * 365, None), // identical a year later: needs AI to confirm
            cand("e", 0x0f0f_1234_5678_9abc, 1, None), // unrelated
            cand("f", base ^ 0b1, 3, Some("g1")),
            cand("g", base ^ 0b1, 3, Some("g1")), // same stack as f
        ];
        let group_ids = |groups: &[(Vec<usize>, bool)]| -> Vec<&str> {
            groups[0]
                .0
                .iter()
                .map(|&i| candidates[i].id.as_str())
                .collect()
        };
        let groups = group_duplicates(&candidates, &HashSet::new(), &no_similarity);
        assert_eq!(groups.len(), 1, "{groups:?}");
        let mut ids = group_ids(&groups);
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["a", "b", "f"],
            "skip the second stacked version and the unconfirmed match a year later"
        );
        assert!(!groups[0].1);

        // When AI confirms they look alike, the identical copy a year later joins.
        let alike = |_: usize, _: usize| Some(0.95_f32);
        let groups = group_duplicates(&candidates, &HashSet::new(), &alike);
        assert_eq!(groups.len(), 1, "{groups:?}");
        let mut ids = group_ids(&groups);
        assert_eq!(ids[0], "d", "newest first");
        ids.sort_unstable();
        assert_eq!(ids, ["a", "b", "d", "f"]);

        // A rejected pair cannot reappear through another copy.
        let mut dismissed = HashSet::new();
        dismissed.insert(ordered_pair("a", "b"));
        dismissed.insert(ordered_pair("a", "d"));
        dismissed.insert(ordered_pair("a", "f"));
        dismissed.insert(ordered_pair("a", "g"));
        let groups = group_duplicates(&candidates, &dismissed, &no_similarity);
        let ids: HashSet<&str> = groups
            .iter()
            .flat_map(|g| g.0.iter().map(|&i| candidates[i].id.as_str()))
            .collect();
        assert!(!ids.contains("a"));
        assert!(ids.contains("b") && ids.contains("f") && !ids.contains("g"));
    }

    #[test]
    fn event_folders_skip_file_names_and_generic_parents() {
        assert_eq!(
            event_folder("Photo Dump/2026/Prague 2026/Day 7 - Last Day/JPEG/4K1A1551.JPG"),
            Some("Prague 2026")
        );
        assert_eq!(
            event_folder(r"Camera Roll\Seattle\Day 3\raw\A.cr3"),
            Some("Seattle")
        );
        assert_eq!(event_folder("JPEG/2026/IMG_1.JPG"), None);
        assert_eq!(event_folder("IMG_1.JPG"), None);
    }

    #[test]
    fn daily_memories_count_before_limiting_and_use_the_visible_stack_cover() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES ('one','One','/one',1,1),('two','Two','/two',1,1);
             INSERT INTO users(id, username, display_name, role, pin_hash, created_at_ms, updated_at_ms)
              VALUES('owner','owner','Owner','admin','test',1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,capture_tz_offset_m,stack_group_id,stack_rank,created_at_ms,updated_at_ms)
             VALUES('east','one','photo',-1,60,NULL,0,1,1),('west','two','photo',0,-60,NULL,0,1,1),
                   ('file','one','photo',1,0,'s',0,1,1),('edit','two','photo',2,0,'s',1,1,1),
                   ('leap','two','photo',1582934400000,0,NULL,0,1,1),
                   ('next','one','photo',1583020800000,0,NULL,0,1,1);"
        )?;
        let admin = RbacScope::AdminAll;
        let viewer = RbacScope::RestrictedFolders(vec!["one".to_owned()]);
        let jan = list_on_this_day(&db, &admin, 1, 1, 2024, 1)?;
        assert_eq!(jan.len(), 1);
        assert_eq!(
            (jan[0].year, jan[0].total, jan[0].items.len()),
            (1970, 2, 1)
        );
        assert_eq!(jan[0].items[0].id, "edit");
        assert_eq!(jan[0].items[0].stack_count, 2);
        let scoped = list_on_this_day(&db, &viewer, 1, 1, 2024, 10)?;
        assert_eq!(
            scoped[0]
                .items
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            ["file", "east"]
        );
        assert_eq!(scoped[0].items[0].stack_count, 1);
        assert_eq!(
            list_on_this_day(&db, &admin, 12, 31, 2024, 1)?[0].year,
            1969
        );
        assert!(list_on_this_day(&db, &viewer, 12, 31, 2024, 1)?.is_empty());
        assert!(list_on_this_day(&db, &admin, 1, 1, 1970, 1)?.is_empty());
        assert!(list_on_this_day(&db, &admin, 2, 28, 2024, 1)?.is_empty());
        assert_eq!(
            list_on_this_day(&db, &admin, 2, 28, 2023, 1)?[0].items[0].id,
            "leap"
        );
        assert_eq!(
            list_on_this_day(&db, &admin, 2, 29, 2024, 1)?[0].items[0].id,
            "leap"
        );
        crate::repo::assets::upsert_user_overrides(
            &db,
            &admin,
            "next",
            "owner",
            &truongphoto_core::models::UpdateOverridesRequest {
                capture_at_ms: Some(100),
                ..Default::default()
            },
        )?;
        let moved = list_on_this_day(&db, &admin, 1, 1, 2024, 1)?;
        assert_eq!(moved[0].items[0].id, "next");
        assert_eq!(moved[0].total, 3);
        assert_eq!(list_tiles_in_range(&db, &admin, 100, 100, 1)?[0].id, "next");
        let mut times = Vec::new();
        visit_tile_moments(&db, &admin, |m| times.push(m.capture_at_ms))?;
        assert_eq!(times, [-1, 0, 2, 100, 1582934400000]);
        Ok(())
    }

    #[test]
    fn yearly_people_use_local_dates_and_visible_distinct_assets() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES ('one','One','/one',1,1),('two','Two','/two',1,1);
             INSERT INTO people(id,is_hidden,created_at_ms,updated_at_ms)
             VALUES('b',0,1,1),('a',0,1,1),('c',1,1,1);
             INSERT INTO assets(id,folder_id,kind,primary_file_id,capture_at_ms,capture_tz_offset_m,created_at_ms,updated_at_ms)
             VALUES('early','one','photo','x',-1,0,1,1),
                   ('late','two','photo','y',0,0,1,1),
                   ('east','one','photo','z',-1,60,1,1);
             INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,person_id,created_at_ms,updated_at_ms,ignored)
             VALUES('f1','early',0,0,1,1,1,1,'a',1,1,0),('f2','early',0,0,1,1,1,1,'a',1,1,0),
                   ('f3','early',0,0,1,1,1,1,'b',1,1,1),('f4','early',0,0,1,1,1,1,'c',1,1,0),
                   ('f5','east',0,0,1,1,1,1,'b',1,1,0),('f6','late',0,0,1,1,1,1,'a',1,1,0);",
        )?;
        let all = people_by_local_year(&db, &RbacScope::AdminAll, 8)?;
        assert_eq!(all[&1969], vec![("a".to_string(), 1)]);
        assert_eq!(all[&1970], vec![("a".to_string(), 1), ("b".to_string(), 1)]);
        let one = people_by_local_year(&db, &RbacScope::RestrictedFolders(vec!["one".into()]), 8)?;
        assert_eq!(one[&1970], vec![("b".to_string(), 1)]);
        assert_eq!(
            people_by_local_year(&db, &RbacScope::AdminAll, 1)?[&1970],
            all[&1970][..1]
        );
        assert!(
            people_by_local_year(&db, &RbacScope::RestrictedFolders(Vec::new()), 8)?.is_empty()
        );
        Ok(())
    }

    #[test]
    fn ignores_low_detail_fingerprints_shared_by_many_photos() {
        let flat: i64 = 0xf0f0_f0f0_f0f0_f0f0_u64 as i64;
        let candidates: Vec<DuplicateCandidate> = (0..20)
            .map(|i| cand(&format!("x{i}"), flat, i * 60 * 24, None))
            .collect();
        assert!(group_duplicates(&candidates, &HashSet::new(), &no_similarity).is_empty());
        // Nearly blank frames (almost no gradient bits) never match either.
        let blank = vec![cand("p", 0b11, 0, None), cand("q", 0b11, 1, None)];
        assert!(group_duplicates(&blank, &HashSet::new(), &no_similarity).is_empty());
    }

    #[test]
    fn compare_each_pair_once_and_stop_on_read_error() {
        let base = 0x5a58_79b4_b0b0_342c;
        let candidates = vec![
            cand("a", base, 0, None),
            cand("b", base, 0, None),
            cand("c", base ^ 1, 0, None),
        ];
        let mut seen = HashSet::new();
        let groups = try_group_duplicates(&candidates, &HashSet::new(), |a, b| {
            assert!(seen.insert((a, b)));
            Ok::<_, ()>(Some(0.1))
        })
        .unwrap();
        assert!(groups.is_empty());
        assert_eq!(seen.len(), 3);
        assert_eq!(
            try_group_duplicates(&candidates, &HashSet::new(), |_, _| Err("disk")),
            Err("disk")
        );
    }

    #[test]
    fn ai_similarity_vetoes_lookalike_fingerprints_and_links_edited_copies() {
        let base: i64 = 0x5a58_79b4_b0b0_342c;
        let candidates = vec![
            cand("sky1", base, 0, None),
            cand("sky2", base ^ 0b11, 1, None), // same fingerprint family, different content
            cand("crop", 0x1234_5678_9abc_def0, 1, None), // different fingerprint, same photo
        ];
        let sim = |a: usize, b: usize| -> Option<f32> {
            let pair = (a.min(b), a.max(b));
            Some(match pair {
                (0, 1) => 0.70,
                (0, 2) => 0.98,
                _ => 0.50,
            })
        };
        let groups = group_duplicates(&candidates, &HashSet::new(), &sim);
        assert_eq!(groups.len(), 1);
        let mut ids: Vec<&str> = groups[0]
            .0
            .iter()
            .map(|&i| candidates[i].id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["crop", "sky1"]);
    }
}
