//! Library insights: duplicate finder, "On this day" memories, and People merge suggestions.

use crate::error::DbResult;
use crate::repo::assets::{build_asset_list_filter, row_to_asset_summary, AssetListQuery};
use rusqlite::{params, params_from_iter, types::Value, Connection};
use std::collections::{HashMap, HashSet};
use truongphoto_core::models::AssetSummary;
use truongphoto_core::rbac::RbacScope;

/// Near-identical photos must differ in at most this many of the 64 dHash bits.
pub const NEAR_DUPLICATE_MAX_BITS: u32 = 5;
/// Near-identical (not bit-identical) photos must be taken within this window: burst shots and
/// re-saved copies keep their capture time, while unrelated low-detail photos (night skies,
/// plain walls) often share a similar fingerprint across days.
pub const NEAR_DUPLICATE_WINDOW_MS: i64 = 15 * 60 * 1000;
/// A fingerprint shared by more photos than this is a low-detail pattern, not one photo.
const DEGENERATE_HASH_MIN_COUNT: usize = 13;

/// A timeline tile with its visual fingerprint, for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCandidate {
    pub id: String,
    pub dhash64: i64,
    pub capture_at_ms: i64,
    pub stack_group_id: Option<String>,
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
        "SELECT a.id, a.dhash64, a.capture_at_ms, a.stack_group_id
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
            dhash64: row.get(1)?,
            capture_at_ms: row.get(2)?,
            stack_group_id: row.get(3)?,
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

/// Groups candidates that look the same: identical fingerprints at any time, or fingerprints
/// within [`NEAR_DUPLICATE_MAX_BITS`] taken within [`NEAR_DUPLICATE_WINDOW_MS`]. Versions in
/// the same stack and dismissed pairs never link. Returns `(member indices, identical)` with
/// members newest first and groups ordered by their newest photo.
pub fn group_duplicates(
    candidates: &[DuplicateCandidate],
    dismissed: &HashSet<(String, String)>,
) -> Vec<(Vec<usize>, bool)> {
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
    order.sort_by_key(|&i| candidates[i].capture_at_ms);

    let mut parent: Vec<usize> = (0..candidates.len()).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let linkable = |a: &DuplicateCandidate, b: &DuplicateCandidate| {
        if a.stack_group_id.is_some() && a.stack_group_id == b.stack_group_id {
            return false;
        }
        !dismissed.contains(&ordered_pair(&a.id, &b.id))
    };
    let union = |parent: &mut Vec<usize>, a: usize, b: usize| {
        let (ra, rb) = (find(parent, a), find(parent, b));
        if ra != rb {
            parent[ra] = rb;
        }
    };

    // Identical fingerprints, whenever they were taken.
    let mut by_hash: HashMap<i64, Vec<usize>> = HashMap::new();
    for &i in &order {
        by_hash.entry(candidates[i].dhash64).or_default().push(i);
    }
    for members in by_hash.values().filter(|m| m.len() > 1) {
        for (k, &a) in members.iter().enumerate() {
            for &b in &members[k + 1..] {
                if linkable(&candidates[a], &candidates[b]) {
                    union(&mut parent, a, b);
                }
            }
        }
    }
    // Near-identical fingerprints taken close together.
    for (k, &a) in order.iter().enumerate() {
        let ca = &candidates[a];
        for &b in &order[k + 1..] {
            let cb = &candidates[b];
            if cb.capture_at_ms - ca.capture_at_ms > NEAR_DUPLICATE_WINDOW_MS {
                break;
            }
            let dist = ((ca.dhash64 as u64) ^ (cb.dhash64 as u64)).count_ones();
            if dist <= NEAR_DUPLICATE_MAX_BITS && linkable(ca, cb) {
                union(&mut parent, a, b);
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in &order {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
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
    });
    out
}

/// Visible photo tiles (stacks collapsed) taken on `month`/`day` in years before `before_year`,
/// newest first, as `(year, summary)`. Dates use each photo's own recorded time zone.
pub fn list_on_this_day(
    conn: &Connection,
    scope: &RbacScope,
    month: u32,
    day: u32,
    before_year: i32,
) -> DbResult<Vec<(i32, AssetSummary)>> {
    let query = AssetListQuery {
        collapse_stacks: true,
        ..AssetListQuery::default()
    };
    let Some((mut params, where_sql)) = build_asset_list_filter(scope, &query)? else {
        return Ok(Vec::new());
    };
    let md_idx = params.len() + 1;
    params.push(Value::Text(format!("{month:02}-{day:02}")));
    let year_idx = params.len() + 1;
    params.push(Value::Integer(i64::from(before_year)));
    let local_secs =
        "(COALESCE(o.capture_at_ms, p.taken_at_ms, v.taken_at_ms, a.capture_at_ms) / 1000 \
                      + COALESCE(a.capture_tz_offset_m, 0) * 60)";
    let sql = format!(
        "SELECT {cols}, CAST(strftime('%Y', {local_secs}, 'unixepoch') AS INTEGER) AS local_year
         FROM assets a
         LEFT JOIN deterministic_photo_meta p ON p.asset_id = a.id
         LEFT JOIN deterministic_video_meta v ON v.asset_id = a.id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         LEFT JOIN asset_files af ON af.id = a.primary_file_id
         WHERE {where_sql}
           AND strftime('%m-%d', {local_secs}, 'unixepoch') = ?{md_idx}
           AND CAST(strftime('%Y', {local_secs}, 'unixepoch') AS INTEGER) < ?{year_idx}
         ORDER BY a.capture_at_ms DESC, a.id DESC",
        cols = crate::repo::assets::ASSET_SUMMARY_JOIN_COLUMNS,
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        let summary = row_to_asset_summary(row)?;
        let year: i64 = row.get(21)?;
        Ok((i32::try_from(year).unwrap_or(0), summary))
    })?;
    let mut out = rows.collect::<Result<Vec<_>, _>>()?;
    let mut summaries: Vec<AssetSummary> = out.iter().map(|(_, s)| s.clone()).collect();
    crate::repo::stacks::hydrate_stack_summaries(conn, scope, &mut summaries)?;
    for ((_, s), hydrated) in out.iter_mut().zip(summaries) {
        *s = hydrated;
    }
    Ok(out)
}

/// Pairs of people the user marked as "not the same person".
pub fn list_person_merge_dismissals(conn: &Connection) -> DbResult<HashSet<(String, String)>> {
    let mut stmt = conn.prepare("SELECT person_a, person_b FROM person_merge_dismissals")?;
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
            dhash64: hash,
            capture_at_ms: minute * 60_000,
            stack_group_id: group.map(str::to_string),
        }
    }

    #[test]
    fn groups_identical_and_nearby_near_identical_photos() {
        let base: i64 = 0x5a58_79b4_b0b0_342c;
        let near = base ^ 0b111; // 3 bits apart
        let candidates = vec![
            cand("a", base, 0, None),
            cand("b", near, 2, None), // burst: near + close in time
            cand("c", base ^ 0b1111, 60 * 24 * 30, None), // near but a month later: not linked
            cand("d", base, 60 * 24 * 365, None), // identical a year later: re-saved copy
            cand("e", 0x0f0f_1234_5678_9abc, 1, None), // unrelated
            cand("f", base ^ 0b1, 3, Some("g1")),
            cand("g", base ^ 0b1, 3, Some("g1")), // same stack as f
        ];
        let groups = group_duplicates(&candidates, &HashSet::new());
        assert_eq!(groups.len(), 1, "{groups:?}");
        let mut ids: Vec<&str> = groups[0]
            .0
            .iter()
            .map(|&i| candidates[i].id.as_str())
            .collect();
        assert_eq!(ids[0], "d", "newest first");
        ids.sort_unstable();
        assert_eq!(ids, ["a", "b", "d", "f", "g"]);
        assert!(!groups[0].1);

        // Dismissing a-b and a-d leaves only the stack-separated near copies f/g linked via b.
        let mut dismissed = HashSet::new();
        dismissed.insert(ordered_pair("a", "b"));
        dismissed.insert(ordered_pair("a", "d"));
        dismissed.insert(ordered_pair("a", "f"));
        dismissed.insert(ordered_pair("a", "g"));
        let groups = group_duplicates(&candidates, &dismissed);
        let ids: HashSet<&str> = groups
            .iter()
            .flat_map(|g| g.0.iter().map(|&i| candidates[i].id.as_str()))
            .collect();
        assert!(!ids.contains("a"));
        assert!(ids.contains("b") && ids.contains("f"));
    }

    #[test]
    fn ignores_low_detail_fingerprints_shared_by_many_photos() {
        let flat: i64 = 0xf0f0_f0f0_f0f0_f0f0_u64 as i64;
        let candidates: Vec<DuplicateCandidate> = (0..20)
            .map(|i| cand(&format!("x{i}"), flat, i * 60 * 24, None))
            .collect();
        assert!(group_duplicates(&candidates, &HashSet::new()).is_empty());
        // Nearly blank frames (almost no gradient bits) never match either.
        let blank = vec![cand("p", 0b11, 0, None), cand("q", 0b11, 1, None)];
        assert!(group_duplicates(&blank, &HashSet::new()).is_empty());
    }
}
