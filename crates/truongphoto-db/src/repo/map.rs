use crate::error::DbResult;
use crate::rbac_sql;
use crate::repo::assets::{parse_cursor, row_to_asset_summary, ASSET_SUMMARY_COLUMNS};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use truongphoto_core::models::{AssetSummary, MapCluster, MapClustersResponse, MapPointsResponse};
use truongphoto_core::rbac::RbacScope;

const DEFAULT_MAP_POINTS_LIMIT: usize = 100;
const MAX_MAP_POINTS_LIMIT: usize = 500;

struct EffectiveGeoRow {
    folder_id: String,
    lat: f64,
    lon: f64,
    capture_at_ms: i64,
    geo_city: Option<String>,
    geo_country: Option<String>,
}

/// Synchronizes `asset_geo_index` with `v_assets_effective` for a single asset.
///
/// Inserts or updates the row when the asset is active (`deleted_at_ms IS NULL AND is_hidden = 0`)
/// and has effective GPS coordinates; otherwise deletes any stale entry from `asset_geo_index`.
pub fn sync_asset_geo(conn: &Connection, asset_id: &str) -> DbResult<()> {
    let row: Option<EffectiveGeoRow> = conn
        .query_row(
            "SELECT
                v.folder_id,
                v.effective_gps_lat,
                v.effective_gps_lon,
                v.effective_capture_at_ms,
                v.effective_geo_city,
                v.effective_geo_country
             FROM v_assets_effective v
             WHERE v.id = ?1
               AND v.deleted_at_ms IS NULL
               AND v.is_hidden = 0
               AND v.effective_gps_lat IS NOT NULL
               AND v.effective_gps_lon IS NOT NULL
             LIMIT 1",
            params![asset_id],
            |r| {
                Ok(EffectiveGeoRow {
                    folder_id: r.get(0)?,
                    lat: r.get(1)?,
                    lon: r.get(2)?,
                    capture_at_ms: r.get(3)?,
                    geo_city: r.get(4)?,
                    geo_country: r.get(5)?,
                })
            },
        )
        .optional()?;

    if let Some(geo) = row {
        conn.execute(
            "INSERT OR REPLACE INTO asset_geo_index (
                asset_id, folder_id, lat, lon, capture_at_ms, geo_city, geo_country
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                asset_id,
                geo.folder_id,
                geo.lat,
                geo.lon,
                geo.capture_at_ms,
                geo.geo_city,
                geo.geo_country
            ],
        )?;
    } else {
        conn.execute(
            "DELETE FROM asset_geo_index WHERE asset_id = ?1",
            params![asset_id],
        )?;
    }

    Ok(())
}

/// Synchronizes `asset_geo_index` for each unique asset ID in `asset_ids`.
pub(crate) fn sync_assets_geo(conn: &Connection, asset_ids: &[String]) -> DbResult<()> {
    let mut seen = HashSet::with_capacity(asset_ids.len());
    for id in asset_ids {
        if seen.insert(id.as_str()) {
            sync_asset_geo(conn, id)?;
        }
    }
    Ok(())
}

/// Counts active, geotagged assets visible under `scope`.
pub fn count_geotagged_assets(conn: &Connection, scope: &RbacScope) -> DbResult<u64> {
    if matches!(scope, RbacScope::AdminAll) {
        return all_locations_count(conn);
    }
    let mut params: Vec<Value> = Vec::new();
    let rbac_clause = rbac_sql::folder_clause("g", scope, &mut params);
    count_in_bounds(conn, &rbac_clause, &params)
}

fn all_locations_count(conn: &Connection) -> DbResult<u64> {
    // COUNT(*) with no WHERE lets SQLite count B-tree pages directly.
    let count: i64 =
        conn.query_row("SELECT COUNT(*) FROM asset_geo_index", [], |row| row.get(0))?;
    Ok(u64::try_from(count).unwrap_or_default())
}

fn count_in_bounds(conn: &Connection, clause: &str, args: &[Value]) -> DbResult<u64> {
    let sql = format!("SELECT COUNT(*) FROM asset_geo_index g WHERE {clause}");
    let count: i64 = conn.query_row(&sql, params_from_iter(args), |row| row.get(0))?;
    Ok(u64::try_from(count).unwrap_or_default())
}

// The coordinate and folder indexes cover the count. Fetching names or
// asset IDs through them requires a second lookup per match in random
// order. A sequential pass wins on broad views of large libraries. Use the
// unfiltered count only to pick a plan, never for a response or its WHERE.
fn scan_hint(conn: &Connection, matches: u64) -> DbResult<&'static str> {
    if matches >= 8192 && matches.saturating_mul(8) >= all_locations_count(conn)? {
        Ok(" NOT INDEXED")
    } else {
        Ok("")
    }
}

fn append_bbox_clause(
    alias: &str,
    scope: &RbacScope,
    min_lat: f64,
    max_lat: f64,
    min_lng: f64,
    max_lng: f64,
    params: &mut Vec<Value>,
) -> Option<String> {
    if !min_lat.is_finite()
        || !max_lat.is_finite()
        || !min_lng.is_finite()
        || !max_lng.is_finite()
        || min_lat > max_lat
    {
        return None;
    }

    let rbac_clause = rbac_sql::folder_clause(alias, scope, params);
    let min_lat_idx = params.len() + 1;
    let max_lat_idx = params.len() + 2;
    params.push(Value::Real(min_lat));
    params.push(Value::Real(max_lat));

    let min_lng_idx = params.len() + 1;
    let max_lng_idx = params.len() + 2;
    params.push(Value::Real(min_lng));
    params.push(Value::Real(max_lng));

    let lon_clause = if min_lng <= max_lng {
        format!("{alias}.lon BETWEEN ?{min_lng_idx} AND ?{max_lng_idx}")
    } else {
        // Anti-meridian wraparound (e.g. min_lng = 170.0, max_lng = -170.0)
        format!("({alias}.lon >= ?{min_lng_idx} OR {alias}.lon <= ?{max_lng_idx})")
    };

    Some(format!(
        "{rbac_clause} AND {alias}.lat BETWEEN ?{min_lat_idx} AND ?{max_lat_idx} AND {lon_clause}"
    ))
}

struct ClusterAccumulator {
    id: String,
    sum_lat: f64,
    sum_lon: f64,
    count: u64,
    cover_asset_id: String,
    newest_capture_at_ms: i64,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    city: Option<String>,
    country: Option<String>,
}

#[inline]
fn extract_clean_opt_str(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    match row.get_ref(idx)?.as_str().ok() {
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        None => Ok(None),
    }
}

/// Computes RBAC-scoped spatial clusters within the requested bounding box for `zoom` (`0..=20`).
///
/// Supports anti-meridian wraparound when `min_lng > max_lng`.
pub fn list_map_clusters(
    conn: &Connection,
    scope: &RbacScope,
    min_lat: f64,
    max_lat: f64,
    min_lng: f64,
    max_lng: f64,
    zoom: u8,
) -> DbResult<MapClustersResponse> {
    let mut params: Vec<Value> = Vec::new();
    let Some(where_clause) =
        append_bbox_clause("g", scope, min_lat, max_lat, min_lng, max_lng, &mut params)
    else {
        return Ok(MapClustersResponse {
            clusters: Vec::new(),
            total_in_view: 0,
        });
    };

    // Opening the map as admin always asks for the whole Mercator
    // world. Avoid counting the same points a second time at startup.
    let hint = if matches!(scope, RbacScope::AdminAll)
        && min_lat <= -85.0
        && max_lat >= 85.0
        && min_lng <= -180.0
        && max_lng >= 180.0
    {
        " NOT INDEXED"
    } else {
        let count = count_in_bounds(conn, &where_clause, &params)?;
        if count == 0 {
            return Ok(MapClustersResponse {
                clusters: Vec::new(),
                total_in_view: 0,
            });
        }
        scan_hint(conn, count)?
    };
    let sql = format!(
        "SELECT g.asset_id, g.lat, g.lon, g.capture_at_ms, g.geo_city, g.geo_country
         FROM asset_geo_index g{hint}
         WHERE {where_clause}"
    );

    let clamped_zoom = zoom.min(20);
    let cell = 360.0 / (2_f64.powi(i32::from(clamped_zoom)) * 6.0);

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut buckets: HashMap<(i64, i64), ClusterAccumulator> = HashMap::new();
    let mut total_in_view: u64 = 0;

    while let Some(row) = rows.next()? {
        let lat: f64 = row.get(1)?;
        let lon: f64 = row.get(2)?;
        let capture_at_ms: i64 = row.get(3)?;

        total_in_view += 1;

        let gy = ((lat + 90.0) / cell).floor() as i64;
        let gx = ((lon + 180.0) / cell).floor() as i64;

        if let Some(acc) = buckets.get_mut(&(gy, gx)) {
            acc.sum_lat += lat;
            acc.sum_lon += lon;
            acc.count += 1;
            acc.min_lat = acc.min_lat.min(lat);
            acc.max_lat = acc.max_lat.max(lat);
            acc.min_lon = acc.min_lon.min(lon);
            acc.max_lon = acc.max_lon.max(lon);

            if capture_at_ms > acc.newest_capture_at_ms {
                let aid = row.get_ref(0)?.as_str().unwrap_or("");
                acc.newest_capture_at_ms = capture_at_ms;
                acc.cover_asset_id.clear();
                acc.cover_asset_id.push_str(aid);
            } else if capture_at_ms == acc.newest_capture_at_ms {
                let aid = row.get_ref(0)?.as_str().unwrap_or("");
                if aid > acc.cover_asset_id.as_str() {
                    acc.cover_asset_id.clear();
                    acc.cover_asset_id.push_str(aid);
                }
            }

            if acc.city.is_none() {
                acc.city = extract_clean_opt_str(row, 4)?;
            }
            if acc.country.is_none() {
                acc.country = extract_clean_opt_str(row, 5)?;
            }
        } else {
            let asset_id: String = row.get(0)?;
            let city = extract_clean_opt_str(row, 4)?;
            let country = extract_clean_opt_str(row, 5)?;
            buckets.insert(
                (gy, gx),
                ClusterAccumulator {
                    id: format!("z{clamped_zoom}_{gy}_{gx}"),
                    sum_lat: lat,
                    sum_lon: lon,
                    count: 1,
                    cover_asset_id: asset_id,
                    newest_capture_at_ms: capture_at_ms,
                    min_lat: lat,
                    max_lat: lat,
                    min_lon: lon,
                    max_lon: lon,
                    city,
                    country,
                },
            );
        }
    }

    let mut accs: Vec<ClusterAccumulator> = buckets.into_values().collect();
    accs.sort_by(|a, b| {
        b.newest_capture_at_ms
            .cmp(&a.newest_capture_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut clusters: Vec<_> = accs
        .into_iter()
        .map(|acc| {
            let count_f = acc.count as f64;
            MapCluster {
                id: acc.id,
                lat: acc.sum_lat / count_f,
                lon: acc.sum_lon / count_f,
                count: acc.count,
                cover_asset_id: acc.cover_asset_id,
                cover_thumb_v: None,
                min_lat: acc.min_lat,
                max_lat: acc.max_lat,
                min_lon: acc.min_lon,
                max_lon: acc.max_lon,
                label: acc.city.or(acc.country),
            }
        })
        .collect();

    crate::repo::assets::fill_cover_versions(
        conn,
        scope,
        clusters
            .iter_mut()
            .map(|c| (c.cover_asset_id.as_str(), &mut c.cover_thumb_v)),
    )?;

    Ok(MapClustersResponse {
        clusters,
        total_in_view,
    })
}

/// Lists RBAC-scoped geotagged `AssetSummary` points inside the requested bounding box.
///
/// Ordered newest-first by `capture_at_ms DESC`. Supports anti-meridian wraparound when `min_lng > max_lng`.
pub fn list_map_points(
    conn: &Connection,
    scope: &RbacScope,
    min_lat: f64,
    max_lat: f64,
    min_lng: f64,
    max_lng: f64,
    limit: usize,
) -> DbResult<MapPointsResponse> {
    list_map_points_page(
        conn,
        scope,
        min_lat,
        max_lat,
        min_lng,
        max_lng,
        MapPointPage {
            limit,
            cursor: None,
        },
    )
}

pub struct MapPointPage<'a> {
    pub limit: usize,
    pub cursor: Option<&'a str>,
}

/// Page within the same geographic bounds. Always reapply the folder scope
/// and count the entire place, even for a continuation request.
pub fn list_map_points_page(
    conn: &Connection,
    scope: &RbacScope,
    min_lat: f64,
    max_lat: f64,
    min_lng: f64,
    max_lng: f64,
    MapPointPage { limit, cursor }: MapPointPage<'_>,
) -> DbResult<MapPointsResponse> {
    let cursor = cursor.map(parse_cursor).transpose()?;
    let effective_limit = if limit == 0 {
        DEFAULT_MAP_POINTS_LIMIT
    } else {
        limit.min(MAX_MAP_POINTS_LIMIT)
    };

    let mut params: Vec<Value> = Vec::new();
    let Some(where_clause) =
        append_bbox_clause("g", scope, min_lat, max_lat, min_lng, max_lng, &mut params)
    else {
        return Ok(MapPointsResponse {
            items: Vec::new(),
            total_count: 0,
            next_cursor: None,
        });
    };

    let total_count = count_in_bounds(conn, &where_clause, &params)?;
    if total_count == 0 {
        return Ok(MapPointsResponse {
            items: Vec::new(),
            total_count,
            next_cursor: None,
        });
    }
    let hint = scan_hint(conn, total_count)?;

    let after = if let Some((time, id)) = cursor {
        let time_idx = params.len() + 1;
        let id_idx = time_idx + 1;
        params.push(Value::Integer(time));
        params.push(Value::Text(id));
        format!(" AND (g.capture_at_ms, g.asset_id) < (?{time_idx}, ?{id_idx})")
    } else {
        String::new()
    };
    let limit_idx = params.len() + 1;
    params.push(Value::Integer((effective_limit + 1) as i64));

    // Resolve metadata only for the visible page and one look-ahead row.
    // Use the index timestamp for the cursor, matching the ordered pair
    // even while a metadata correction is being propagated.
    let list_sql = format!(
        "WITH page AS MATERIALIZED (
            SELECT g.asset_id, g.capture_at_ms FROM asset_geo_index g{hint}
            WHERE {where_clause}{after}
            ORDER BY g.capture_at_ms DESC, g.asset_id DESC
            LIMIT ?{limit_idx}
         )
         SELECT {ASSET_SUMMARY_COLUMNS}, page.capture_at_ms AS geo_time
         FROM page JOIN v_assets_effective v ON v.id = page.asset_id
         ORDER BY page.capture_at_ms DESC, page.asset_id DESC"
    );
    let mut stmt = conn.prepare(&list_sql)?;
    let time_idx = stmt.column_index("geo_time")?;
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut items: Vec<AssetSummary> = Vec::with_capacity(effective_limit);
    let mut last_time = 0i64;
    let mut next_cursor = None;
    while let Some(row) = rows.next()? {
        if items.len() == effective_limit {
            next_cursor = items.last().map(|a| format!("{last_time}:{}", a.id));
            break;
        }
        items.push(row_to_asset_summary(row)?);
        last_time = row.get(time_idx)?;
    }
    Ok(MapPointsResponse {
        items,
        next_cursor,
        total_count,
    })
}
