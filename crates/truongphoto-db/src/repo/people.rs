use crate::error::{DbError, DbResult};
use crate::rbac_sql;
use crate::repo::assets::{parse_cursor, row_to_asset_summary, ASSET_SUMMARY_COLUMNS};
use crate::repo::{ai, bool_to_int, to_sql_err, with_savepoint};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension, Row};
use std::collections::HashSet;
use truongphoto_core::models::{
    AssetSummary, FaceView, PersonSummary, ReassignFaceResponse, UpdatePersonRequest,
};
use truongphoto_core::rbac::RbacScope;
use uuid::Uuid;

mod appearances;
pub use appearances::{independent_sightings, FaceSighting, FACE_SOURCE_JOINS, FACE_SOURCE_SQL};

const DEFAULT_PERSON_ASSETS_LIMIT: usize = 100;
const MAX_PERSON_ASSETS_LIMIT: usize = 500;

fn person_summary_select_sql(
    cover_pin_clause: &str,
    cover_fallback_clause: &str,
    count_clause: &str,
) -> String {
    let count=format!("(SELECT COUNT(*) FROM faces fc JOIN assets fca ON fca.id=fc.asset_id
        WHERE fc.person_id=p.id AND fc.ignored=0 AND fca.deleted_at_ms IS NULL AND fca.is_hidden=0 AND {count_clause})");
    summary_select(cover_pin_clause, cover_fallback_clause, &count)
}

fn summary_select(cover_pin_clause: &str, cover_fallback_clause: &str, count: &str) -> String {
    format!(
        "SELECT
            p.id,
            p.name,
            p.is_hidden,
            p.is_pinned,
            COALESCE(
                (
                    SELECT cf.id
                    FROM faces cf
                    JOIN assets ca ON ca.id = cf.asset_id
                    WHERE cf.id = p.cover_face_id
                      AND cf.person_id = p.id
                     AND cf.ignored = 0
                      AND ca.deleted_at_ms IS NULL
                      AND ca.is_hidden = 0
                      AND {cover_pin_clause}
                    LIMIT 1
                ),
                (
                    SELECT ff.id
                    FROM faces ff
                    JOIN assets fa ON fa.id = ff.asset_id
                    WHERE ff.person_id = p.id
                     AND ff.ignored = 0
                      AND fa.deleted_at_ms IS NULL
                      AND fa.is_hidden = 0
                      AND {cover_fallback_clause}
                    ORDER BY ff.det_score DESC, ff.created_at_ms ASC, ff.id ASC
                    LIMIT 1
                )
            ) AS effective_cover_face_id,
            {count} AS face_count,
            p.created_at_ms,
            p.updated_at_ms"
    )
}

fn row_to_person_summary(row: &Row<'_>) -> rusqlite::Result<PersonSummary> {
    let face_count: i64 = row.get(5)?;
    Ok(PersonSummary {
        id: row.get(0)?,
        name: row.get(1)?,
        is_hidden: row.get::<_, i64>(2)? != 0,
        is_pinned: row.get::<_, i64>(3)? != 0,
        cover_face_id: row.get(4)?,
        face_count: u64::try_from(face_count).unwrap_or(0),
        created_at_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

/// Recheck the exact profiles shown on a review card inside the writer.
pub fn check_versions<'a>(
    conn: &Connection,
    ids: impl IntoIterator<Item = &'a String>,
    versions: &std::collections::BTreeMap<String, i64>,
) -> DbResult<()> {
    let mut check = conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM people WHERE id=?1 AND updated_at_ms=?2)")?;
    for id in ids {
        let version = versions.get(id).ok_or_else(|| {
            DbError::InvalidArgument(
                "Missing profile revision. Refresh People and try again.".into(),
            )
        })?;
        if !check.query_row(params![id, version], |r| r.get::<_, bool>(0))? {
            return Err(DbError::Conflict(
                "A selected profile changed. Review the matches again.".into(),
            ));
        }
    }
    Ok(())
}

/// The review token must advance even for two edits in one clock tick.
pub fn touch_profile(db: &Connection, id: &str, now: i64) -> DbResult<()> {
    db.prepare_cached("UPDATE people SET updated_at_ms=MAX(updated_at_ms+1,?1) WHERE id=?2")?
        .execute(params![now, id])?;
    Ok(())
}

pub fn get_person_admin_unfiltered(
    conn: &Connection,
    person_id: &str,
) -> DbResult<Option<PersonSummary>> {
    let select_head = person_summary_select_sql("1 = 1", "1 = 1", "1 = 1");
    let sql = format!("{select_head} FROM people p WHERE p.id = ?1");
    let row = conn
        .query_row(&sql, params![person_id], row_to_person_summary)
        .optional()?;
    Ok(row)
}

/// Only the columns chat uses, with the same visibility rule as People.
/// Avoid fetching a cover and counting every face on each message.
pub struct NamedPerson {
    pub id: String,
    pub name: String,
}

pub fn named_people(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<NamedPerson>> {
    let mut args = Vec::new();
    let allowed = rbac_sql::folder_clause("a", scope, &mut args);
    let sql = format!(
        "SELECT p.id, trim(p.name) FROM people p
         WHERE p.is_hidden = 0 AND trim(p.name) != ''
           AND EXISTS (SELECT 1 FROM faces f JOIN assets a ON a.id = f.asset_id
                       WHERE f.person_id = p.id AND f.ignored = 0 AND a.deleted_at_ms IS NULL
                         AND a.is_hidden = 0 AND {allowed})
         ORDER BY p.is_pinned DESC, p.name COLLATE NOCASE, p.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
        Ok(NamedPerson {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Lists non-hidden people visible under `scope` with strict allowed-folder invariant enforcement:
/// - Only returns people having at least one face on a non-deleted, non-hidden asset in `scope`.
/// - `face_count` counts strictly faces on non-deleted, non-hidden assets in `scope`.
/// - `cover_face_id` uses `p.cover_face_id` ONLY when its asset is in `scope` and active;
///   otherwise falls back to the highest-`det_score` face for `p.id` in `scope`.
pub fn list_people(conn: &Connection, scope: &RbacScope) -> DbResult<Vec<PersonSummary>> {
    list_people_filtered(conn, scope, false)
}

/// Lists people visible under `scope`, optionally including hidden clusters (`include_hidden`).
pub fn list_people_filtered(
    conn: &Connection,
    scope: &RbacScope,
    include_hidden: bool,
) -> DbResult<Vec<PersonSummary>> {
    let mut params: Vec<Value> = Vec::new();
    let cover_pin_clause = rbac_sql::folder_clause("ca", scope, &mut params);
    let cover_fallback_clause = rbac_sql::folder_clause("fa", scope, &mut params);
    let count_clause = rbac_sql::folder_clause("fca", scope, &mut params);
    let exists_clause = rbac_sql::folder_clause("ea", scope, &mut params);

    let select_head =
        person_summary_select_sql(&cover_pin_clause, &cover_fallback_clause, &count_clause);
    let hidden_clause = if include_hidden {
        "1 = 1"
    } else {
        "p.is_hidden = 0"
    };

    let sql = format!(
        "{select_head}
         FROM people p
         WHERE {hidden_clause}
           AND EXISTS (
               SELECT 1
               FROM faces ef
               JOIN assets ea ON ea.id = ef.asset_id
               WHERE ef.person_id = p.id AND ef.ignored = 0
                 AND ea.deleted_at_ms IS NULL
                 AND ea.is_hidden = 0
                 AND {exists_clause}
           )
         ORDER BY p.is_pinned DESC, face_count DESC, p.created_at_ms ASC, p.id ASC"
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), row_to_person_summary)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

#[derive(serde::Serialize, Default)]
pub struct PeoplePage {
    pub items: Vec<PersonSummary>,
    pub next_cursor: Option<String>,
    pub total_count: usize,
    pub small_count: usize,
    pub visible_count: usize,
}

pub type PeopleAfter = (i64, i64, i64, String);

/// Hydrate only the requested profiles. Used for paged grids and the
/// review preview where groups can span several pages or sections.
pub fn summaries_by_id(
    db: &Connection,
    scope: &RbacScope,
    ids: &[String],
    hidden: bool,
) -> DbResult<Vec<PersonSummary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        Value::Text(serde_json::json!(ids).to_string()),
        Value::Integer(i64::from(hidden)),
    ];
    let pin = rbac_sql::folder_clause("ca", scope, &mut args);
    let fallback = rbac_sql::folder_clause("fa", scope, &mut args);
    let count = rbac_sql::folder_clause("fca", scope, &mut args);
    let select = person_summary_select_sql(&pin, &fallback, &count);
    let sql = format!(
        "{select} FROM json_each(?1) ids JOIN people p ON p.id=ids.value
        WHERE (?2 OR p.is_hidden=0) ORDER BY ids.key"
    );
    let mut stmt = db.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), row_to_person_summary)?;
    Ok(rows
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|p| p.face_count > 0)
        .collect())
}

fn group_placement_sql(allowed: &str, check_from: usize, profile_filter: &str) -> String {
    // The same counter drives recognition, examples and section placement.
    // Keep raw face totals for the cards and stable pagination. Skip the more
    // expensive grouping step when the raw total already settles placement.
    format!("WITH visible AS MATERIALIZED (
      SELECT p.id,-p.is_pinned AS pin,p.created_at_ms AS created,(COALESCE(trim(p.name),'')!='') AS named,
        (SELECT COUNT(*) FROM faces f JOIN assets a ON a.id=f.asset_id
           WHERE f.person_id=p.id AND f.ignored=0 AND a.is_hidden=0 AND a.deleted_at_ms IS NULL AND {allowed}) AS sightings
      FROM people p WHERE {profile_filter}
    ), sources AS MATERIALIZED (
      SELECT *,CASE WHEN sightings>={check_from} AND pin=0 AND named=0 THEN (
        SELECT tp_appearances({FACE_SOURCE_SQL})
        FROM faces f JOIN assets a ON a.id=f.asset_id
        {FACE_SOURCE_JOINS}
        WHERE f.person_id=visible.id AND f.ignored=0 AND a.is_hidden=0
          AND a.deleted_at_ms IS NULL AND {allowed}
      ) ELSE sightings END AS photos
      FROM visible WHERE sightings>0
    ), groups AS MATERIALIZED (
      SELECT id,pin,-sightings AS weight,created,named,(named=0 AND pin=0 AND photos<6) AS small,
        (named=0 AND pin=0 AND photos BETWEEN 2 AND 5) AS recurring
      FROM sources
    )")
}

/// The visible, unfiltered People order for a single folder scope. It contains
/// only sort keys and section membership. Names and cover faces are read from
/// the database on each page. Never reuse this across library revisions.
pub struct PeopleOrder {
    scope: RbacScope,
    rows: Vec<PersonPosition>,
}

struct PersonPosition {
    key: PeopleAfter,
    small: bool,
    recurring: bool,
    named: bool,
}

impl PeopleOrder {
    pub fn supports(section: &str, query: &str) -> bool {
        query.trim().is_empty()
            && matches!(
                section,
                "people" | "discover" | "recurring" | "all" | "named"
            )
    }

    pub fn load(db: &Connection, scope: &RbacScope) -> DbResult<Option<Self>> {
        // Bound the one-entry cache even for libraries with huge numbers
        // of unnamed faces. Larger libraries can always use SQL-only paging.
        const MAX_PROFILES: usize = 40_000;
        const MAX_BYTES: usize = 4 * 1024 * 1024;
        let count =
            db.query_row("SELECT COUNT(*) FROM people", [], |r| r.get::<_, i64>(0))? as usize;
        if count > MAX_PROFILES {
            return Ok(None);
        }
        let mut args = Vec::new();
        let allowed = rbac_sql::folder_clause("a", scope, &mut args);
        appearances::ensure_counter(db)?;
        let groups = group_placement_sql(&allowed, 2, "p.is_hidden=0");
        let sql=format!("{groups} SELECT pin,weight,created,id,small,recurring,named FROM groups ORDER BY pin,weight,created,id");
        let mut stmt = db.prepare_cached(&sql)?;
        let mut positions = stmt.query(params_from_iter(args))?;
        let mut rows = Vec::with_capacity(count);
        let mut bytes = rows.capacity() * std::mem::size_of::<PersonPosition>();
        while let Some(row) = positions.next()? {
            let id: String = row.get(3)?;
            bytes += id.capacity();
            if rows.len() >= count || bytes > MAX_BYTES {
                return Ok(None);
            }
            rows.push(PersonPosition {
                key: (row.get(0)?, row.get(1)?, row.get(2)?, id),
                small: row.get(4)?,
                recurring: row.get(5)?,
                named: row.get(6)?,
            });
        }
        Ok(Some(Self {
            scope: scope.clone(),
            rows,
        }))
    }

    pub fn page(
        &self,
        db: &Connection,
        scope: &RbacScope,
        section: &str,
        limit: usize,
        after: Option<PeopleAfter>,
    ) -> DbResult<PeoplePage> {
        if &self.scope != scope || !Self::supports(section, "") {
            return Err(DbError::InvalidArgument(
                "This People list needs to be refreshed.".into(),
            ));
        }
        let limit = limit.clamp(1, 500);
        let mut page = PeoplePage {
            visible_count: self.rows.len(),
            ..Default::default()
        };
        let mut ids = Vec::with_capacity(limit);
        let mut tail = None;
        for row in &self.rows {
            page.small_count += usize::from(row.small);
            let included = match section {
                "people" => !row.small,
                "discover" => row.small,
                "recurring" => row.recurring,
                "named" => row.named,
                _ => true,
            };
            if !included {
                continue;
            }
            page.total_count += 1;
            if after.as_ref().is_some_and(|cursor| &row.key <= cursor) {
                continue;
            }
            if ids.len() < limit {
                ids.push(row.key.3.clone());
                tail = Some(&row.key);
            } else if page.next_cursor.is_none() {
                page.next_cursor = Some(serde_json::json!(tail).to_string());
            }
        }
        page.items = summaries_by_id(db, scope, &ids, false)?;
        Ok(page)
    }
}

/// Count only allowed sightings. Do not sort or decode all cover faces to
/// discard most of them while paging. The cursor includes every tie-breaker.
pub fn people_page(
    db: &Connection,
    scope: &RbacScope,
    section: &str,
    query: &str,
    limit: usize,
    after: Option<PeopleAfter>,
) -> DbResult<PeoplePage> {
    // Normal paging uses 100. A refresh of an already expanded grid can
    // fetch up to five pages from one scoped count and sort.
    let limit = limit.clamp(1, 500);
    let q = person_lookup_key(query);
    let visibility = match section {
        "hidden" => 1,
        "exact_all" if matches!(scope, RbacScope::AdminAll) && !q.is_empty() => 2,
        "exact_all" => {
            return Err(DbError::InvalidArgument(
                "An admin and a profile name are required.".into(),
            ))
        }
        _ => 0,
    };
    // SQLite's default lower() only folds ASCII. Match international
    // names consistently with the chat resolver before counting faces.
    let selected = if q.is_empty() {
        Value::Null
    } else {
        let mut stmt =
            db.prepare_cached("SELECT id,name FROM people WHERE is_hidden=?1 OR ?1=2")?;
        let mut rows = stmt.query([visibility])?;
        let mut matched = Vec::new();
        while let Some(r) = rows.next()? {
            let name = r.get::<_, Option<String>>(1)?;
            let yes = if matches!(section, "exact" | "exact_all") {
                name.is_some_and(|n| person_lookup_key(&n) == q)
            } else {
                person_lookup_key(name.as_deref().unwrap_or("Unnamed")).contains(&q)
            };
            if yes {
                matched.push(r.get::<_, String>(0)?);
            }
        }
        if matched.is_empty() {
            return Ok(PeoplePage::default());
        }
        Value::Text(serde_json::json!(matched).to_string())
    };
    let mut args = vec![
        selected,
        Value::Integer((limit + 1) as i64),
        Value::Integer(visibility),
    ];
    let allowed = rbac_sql::folder_clause("a", scope, &mut args);
    let check_from = if section == "recurring" { 2 } else { 6 };
    let condition = match section {
        "people" => "small=0",
        "discover" => "small=1",
        "recurring" => "recurring=1",
        "named" | "exact" | "exact_all" => "named=1",
        "hidden" | "all" => "1",
        _ => return Err(DbError::InvalidArgument("Unknown People section.".into())),
    };
    let cursor = if let Some((pinned, count, created, id)) = after {
        let i = args.len() + 1;
        args.extend([
            Value::Integer(pinned),
            Value::Integer(count),
            Value::Integer(created),
            Value::Text(id),
        ]);
        format!(
            "AND (pin,weight,created,id)>(?{},?{},?{},?{})",
            i,
            i + 1,
            i + 2,
            i + 3
        )
    } else {
        String::new()
    };
    let pin = rbac_sql::folder_clause("ca", scope, &mut args);
    let fallback = rbac_sql::folder_clause("fa", scope, &mut args);
    let summary = summary_select(&pin, &fallback, "-page.weight");
    appearances::ensure_counter(db)?;
    let groups = group_placement_sql(
        &allowed,
        check_from,
        "(p.is_hidden=?3 OR ?3=2) AND (?1 IS NULL OR p.id IN (SELECT value FROM json_each(?1)))",
    );
    let sql=format!("{groups}, stats AS (
      SELECT COUNT(*) FILTER (WHERE {condition}) AS n,COUNT(*) FILTER(WHERE small=1) AS small_count,COUNT(*) AS visible FROM groups
    ), page AS MATERIALIZED (
      SELECT * FROM groups WHERE {condition} {cursor} ORDER BY pin,weight,created,id LIMIT ?2
    )
    {summary},stats.n,stats.small_count,stats.visible
      FROM stats LEFT JOIN page ON 1 LEFT JOIN people p ON p.id=page.id
      ORDER BY page.pin,page.weight,page.created,page.id");
    let mut stmt = db.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(args))?;
    let mut page = PeoplePage::default();
    let mut tail = None;
    while let Some(row) = rows.next()? {
        page.total_count = row.get::<_, i64>(8)? as usize;
        page.small_count = row.get::<_, i64>(9)? as usize;
        page.visible_count = row.get::<_, i64>(10)? as usize;
        if matches!(row.get_ref(0)?, rusqlite::types::ValueRef::Null) {
            break;
        }
        if page.items.len() == limit {
            page.next_cursor = tail;
            break;
        }
        let person = row_to_person_summary(row)?;
        if page.items.len() + 1 == limit {
            let key: PeopleAfter = (
                -i64::from(person.is_pinned),
                -(person.face_count as i64),
                person.created_at_ms,
                person.id.clone(),
            );
            tail = Some(serde_json::json!(key).to_string());
        }
        page.items.push(person);
    }
    Ok(page)
}

/// Fetches a single person by ID strictly under `scope`.
///
/// Returns `Ok(None)` if the person does not exist or has 0 active faces in `scope`.
pub fn get_person_by_id(
    conn: &Connection,
    scope: &RbacScope,
    person_id: &str,
) -> DbResult<Option<PersonSummary>> {
    let mut params: Vec<Value> = vec![Value::Text(person_id.to_string())];
    let cover_pin_clause = rbac_sql::folder_clause("ca", scope, &mut params);
    let cover_fallback_clause = rbac_sql::folder_clause("fa", scope, &mut params);
    let count_clause = rbac_sql::folder_clause("fca", scope, &mut params);
    let exists_clause = rbac_sql::folder_clause("ea", scope, &mut params);

    let select_head =
        person_summary_select_sql(&cover_pin_clause, &cover_fallback_clause, &count_clause);
    let sql = format!(
        "{select_head}
         FROM people p
         WHERE p.id = ?1
           AND EXISTS (
               SELECT 1
               FROM faces ef
               JOIN assets ea ON ea.id = ef.asset_id
               WHERE ef.person_id = p.id AND ef.ignored = 0
                 AND ea.deleted_at_ms IS NULL
                 AND ea.is_hidden = 0
                 AND {exists_clause}
           )"
    );

    let row = conn
        .query_row(&sql, params_from_iter(params), row_to_person_summary)
        .optional()?;
    Ok(row)
}

/// Lists active, non-deleted assets containing `person_id` strictly within `scope`.
///
/// Returns `(items, next_cursor, total_count)`.
pub fn list_person_assets(
    conn: &Connection,
    scope: &RbacScope,
    person_id: &str,
    cursor: Option<&str>,
    limit: usize,
) -> DbResult<(Vec<AssetSummary>, Option<String>, i64)> {
    let eff_limit = if limit == 0 {
        DEFAULT_PERSON_ASSETS_LIMIT
    } else {
        limit.min(MAX_PERSON_ASSETS_LIMIT)
    };

    let mut base_params: Vec<Value> = vec![Value::Text(person_id.to_string())];
    let rbac_clause = rbac_sql::folder_clause("v", scope, &mut base_params);
    let base_where = format!(
        "v.deleted_at_ms IS NULL
         AND v.is_hidden = 0
         AND {rbac_clause}
         AND v.id IN (
             SELECT f.asset_id
             FROM faces f
             WHERE f.person_id = ?1 AND f.ignored = 0
         )"
    );

    let count_sql = format!("SELECT COUNT(*) FROM assets v WHERE {base_where}");
    let total_count: i64 =
        conn.query_row(&count_sql, params_from_iter(base_params.clone()), |row| {
            row.get(0)
        })?;

    if total_count == 0 {
        return Ok((Vec::new(), None, 0));
    }

    let mut page_params = base_params;
    let mut page_where = base_where;
    if let Some(cursor_str) = cursor {
        let (cursor_ts, cursor_id) = parse_cursor(cursor_str)?;
        let ts_idx = page_params.len() + 1;
        let id_idx = page_params.len() + 2;
        page_params.push(Value::Integer(cursor_ts));
        page_params.push(Value::Text(cursor_id));
        page_where =
            format!("{page_where} AND (v.effective_capture_at_ms, v.id) < (?{ts_idx}, ?{id_idx})");
    }

    let limit_idx = page_params.len() + 1;
    page_params.push(Value::Integer((eff_limit + 1) as i64));

    let list_sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS}
         FROM v_assets_effective v
         WHERE {page_where}
         ORDER BY v.effective_capture_at_ms DESC, v.id DESC
         LIMIT ?{limit_idx}"
    );

    let mut stmt = conn.prepare(&list_sql)?;
    let mut items = stmt
        .query_map(params_from_iter(page_params), row_to_asset_summary)?
        .collect::<Result<Vec<_>, _>>()?;

    let next_cursor = if items.len() > eff_limit {
        items.truncate(eff_limit);
        items
            .last()
            .map(|item| format!("{}:{}", item.capture_at_ms, item.id))
    } else {
        None
    };

    Ok((items, next_cursor, total_count))
}

/// Applies partial admin updates (`name`, `is_hidden`, `is_pinned`, `cover_face_id`) to `person_id`.
pub fn update_person(
    conn: &Connection,
    person_id: &str,
    req: &UpdatePersonRequest,
    now_ms: i64,
) -> DbResult<Option<PersonSummary>> {
    let existing: Option<(Option<String>, i64, i64, Option<String>)> = conn
        .query_row(
            "SELECT name, is_hidden, is_pinned, cover_face_id FROM people WHERE id = ?1",
            params![person_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let Some((cur_name, cur_hidden, cur_pinned, cur_cover)) = existing else {
        return Ok(None);
    };

    let next_name = match &req.name {
        Some(n) => {
            let trimmed = n.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => cur_name,
    };
    let next_hidden = req.is_hidden.map(bool_to_int).unwrap_or(cur_hidden);
    let next_pinned = req.is_pinned.map(bool_to_int).unwrap_or(cur_pinned);

    let next_cover = match &req.cover_face_id {
        Some(fid) => {
            let belongs: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM faces WHERE id = ?1 AND person_id = ?2 AND ignored = 0 LIMIT 1",
                    params![fid, person_id],
                    |row| row.get(0),
                )
                .optional()?;
            if belongs.is_none() {
                return Err(DbError::InvalidArgument(format!(
                    "face '{fid}' does not belong to person '{person_id}'"
                )));
            }
            Some(fid.clone())
        }
        None => cur_cover,
    };

    conn.execute(
        "UPDATE people
         SET name = ?1, is_hidden = ?2, is_pinned = ?3, cover_face_id = ?4, updated_at_ms = MAX(updated_at_ms+1, ?5)
         WHERE id = ?6",
        params![
            next_name,
            next_hidden,
            next_pinned,
            next_cover,
            now_ms,
            person_id
        ],
    )?;

    get_person_admin_unfiltered(conn, person_id)
}

pub use truongphoto_core::person_lookup_key;

/// Merge protection stays strict even when two names match a search.
pub fn name_key(name: Option<&str>) -> Option<String> {
    let name = name?.trim();
    (!name.is_empty()).then(|| name.to_lowercase())
}

/// Merges `source_ids` into `target_id`, reassigning all faces and deleting source people & centroids.
///
/// Returns `Ok(None)` if `target_id` does not exist.
pub fn merge_people(
    conn: &Connection,
    source_ids: &[String],
    target_id: &str,
    now_ms: i64,
    respect_not_same: bool,
) -> DbResult<Option<(PersonSummary, u64)>> {
    let target_exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM people WHERE id = ?1 LIMIT 1",
            params![target_id],
            |row| row.get(0),
        )
        .optional()?;
    if target_exists.is_none() {
        return Ok(None);
    }

    // Load identity details once. Rechecking through SQLite's binary
    // string comparison would silently skip a reviewed case-only match.
    let mut visible = std::collections::HashMap::new();
    if respect_not_same {
        let ids = serde_json::to_string(source_ids)?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, name FROM people WHERE is_hidden=0
             AND (id=?1 OR id IN (SELECT value FROM json_each(?2)))",
        )?;
        let mut rows = stmt.query(params![target_id, ids])?;
        while let Some(row) = rows.next()? {
            let name = row.get::<_, Option<String>>(1)?;
            visible.insert(row.get::<_, String>(0)?, name_key(name.as_deref()));
        }
    }

    // With `respect_not_same`, never merge people the user said are different ("not the
    // same"), with the target or with each other: following chains of suggestions ("Merge
    // all") could otherwise join them, and the merge would drop that answer.
    let said_different = |a: &str, b: &str| -> DbResult<bool> {
        if !respect_not_same {
            return Ok(false);
        }
        let (Some(left), Some(right)) = (visible.get(a), visible.get(b)) else {
            return Ok(true);
        };
        if left.is_some() && right.is_some() && left != right {
            return Ok(true);
        }
        let (lo, hi) = if a < b { (a, b) } else { (b, a) };
        Ok(conn
            .query_row(
                "SELECT 1 FROM person_merge_dismissals WHERE person_a = ?1 AND person_b = ?2
                 UNION ALL
                 SELECT 1 FROM people_auto_exclusions WHERE person_a = ?1 AND person_b = ?2
                 UNION ALL
                 SELECT 1 FROM faces a JOIN faces b ON a.asset_id=b.asset_id
                    WHERE a.person_id=?1 AND b.person_id=?2
                 LIMIT 1",
                params![lo, hi],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    let mut clean_sources: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for sid in source_ids {
        if sid == target_id || !seen.insert(sid.as_str()) || said_different(sid, target_id)? {
            continue;
        }
        let mut clash = false;
        for kept in &clean_sources {
            if said_different(sid, kept)? {
                clash = true;
                break;
            }
        }
        if !clash {
            clean_sources.push(sid.clone());
        }
    }

    let merged_faces = with_savepoint(conn, "merge_people", || {
        let mut total_moved = 0u64;
        if !clean_sources.is_empty() {
            carry_over_person_details(conn, &clean_sources, target_id)?;
            for sid in &clean_sources {
                rekey_merge_dismissals(conn, sid, target_id)?;
            }
            repoint_smart_albums(conn, &clean_sources, target_id)?;
        }
        if !clean_sources.is_empty() {
            for chunk in clean_sources.chunks(400) {
                let mut move_params: Vec<Value> =
                    vec![Value::Text(target_id.to_string()), Value::Integer(now_ms)];
                let mut placeholders = Vec::with_capacity(chunk.len());
                for (idx, sid) in chunk.iter().enumerate() {
                    move_params.push(Value::Text(sid.clone()));
                    placeholders.push(format!("?{}", idx + 3));
                }
                let ph_sql = placeholders.join(", ");

                let move_sql = format!(
                    "UPDATE faces
                     SET person_id = ?1, updated_at_ms = ?2
                     WHERE person_id IN ({ph_sql})"
                );
                let moved = conn.execute(&move_sql, params_from_iter(move_params))?;
                total_moved += u64::try_from(moved).unwrap_or(0);

                let del_params: Vec<Value> = chunk.iter().cloned().map(Value::Text).collect();
                let mut del_ph = Vec::with_capacity(chunk.len());
                for idx in 0..chunk.len() {
                    del_ph.push(format!("?{}", idx + 1));
                }
                let del_ph_sql = del_ph.join(", ");

                let del_cent_sql =
                    format!("DELETE FROM person_centroids WHERE person_id IN ({del_ph_sql})");
                conn.execute(&del_cent_sql, params_from_iter(del_params.clone()))?;

                let del_people_sql = format!("DELETE FROM people WHERE id IN ({del_ph_sql})");
                conn.execute(&del_people_sql, params_from_iter(del_params))?;
            }
        }

        if !clean_sources.is_empty() {
            touch_profile(conn, target_id, now_ms)?;
        }
        Ok(total_moved)
    })?;

    let Some(summary) = get_person_admin_unfiltered(conn, target_id)? else {
        return Ok(None);
    };
    Ok(Some((summary, merged_faces)))
}

/// Saved searches (smart albums) that name a merged-away person name the kept one instead, so
/// they don't quietly match nothing (or stop excluding someone) after a merge.
fn repoint_smart_albums(conn: &Connection, source_ids: &[String], target_id: &str) -> DbResult<()> {
    let sources: HashSet<&str> = source_ids.iter().map(String::as_str).collect();
    let rows: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT id, request_json FROM smart_albums")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, json) in rows {
        let Ok(mut req) = serde_json::from_str::<serde_json::Value>(&json) else {
            continue;
        };
        let mut changed = false;
        for key in ["person_ids", "exclude_person_ids"] {
            let Some(list) = req.get_mut(key).and_then(|v| v.as_array_mut()) else {
                continue;
            };
            if !list
                .iter()
                .any(|v| v.as_str().is_some_and(|s| sources.contains(s)))
            {
                continue;
            }
            let mut seen = HashSet::new();
            let next: Vec<serde_json::Value> = list
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| if sources.contains(s) { target_id } else { s })
                .filter(|s| seen.insert(s.to_string()))
                .map(|s| serde_json::Value::String(s.to_string()))
                .collect();
            *list = next;
            changed = true;
        }
        if changed {
            conn.execute(
                "UPDATE smart_albums SET request_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&req)?, id],
            )?;
        }
    }
    Ok(())
}

/// Keeps what the user set on merged-away people: an unnamed target takes the name of the
/// largest named source (so merging "Ann" into an unnamed group never loses "Ann"), and the
/// target stays pinned if any source was pinned.
fn carry_over_person_details(
    conn: &Connection,
    source_ids: &[String],
    target_id: &str,
) -> DbResult<()> {
    let target_named: bool = conn.query_row(
        "SELECT name IS NOT NULL AND TRIM(name) != '' FROM people WHERE id = ?1",
        params![target_id],
        |row| row.get(0),
    )?;
    let mut best: Option<(String, i64)> = None;
    let mut any_pinned = false;
    for sid in source_ids {
        let row: Option<(Option<String>, i64, i64)> = conn
            .query_row(
                "SELECT p.name, p.is_pinned,
                        (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id)
                 FROM people p WHERE p.id = ?1",
                params![sid],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((name, pinned, faces)) = row else {
            continue;
        };
        any_pinned |= pinned != 0;
        if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
            if best.as_ref().is_none_or(|(_, f)| faces > *f) {
                best = Some((name, faces));
            }
        }
    }
    if !target_named {
        if let Some((name, _)) = best {
            conn.execute(
                "UPDATE people SET name = ?1 WHERE id = ?2",
                params![name, target_id],
            )?;
        }
    }
    if any_pinned {
        conn.execute(
            "UPDATE people SET is_pinned = 1 WHERE id = ?1",
            params![target_id],
        )?;
    }
    Ok(())
}

/// Moves "not the same person" answers about `source_id` onto `target_id`, so an answer still
/// holds after the person it was about is merged into someone else.
fn rekey_merge_dismissals(conn: &Connection, source_id: &str, target_id: &str) -> DbResult<()> {
    conn.execute(
        "INSERT OR IGNORE INTO person_merge_dismissals (person_a, person_b, created_at_ms)
         SELECT CASE WHEN other < ?2 THEN other ELSE ?2 END,
                CASE WHEN other < ?2 THEN ?2 ELSE other END,
                created_at_ms
         FROM (SELECT CASE WHEN person_a = ?1 THEN person_b ELSE person_a END AS other,
                      created_at_ms
               FROM person_merge_dismissals
               WHERE person_a = ?1 OR person_b = ?1)
         WHERE other != ?2",
        params![source_id, target_id],
    )?;
    conn.execute(
        "DELETE FROM person_merge_dismissals WHERE person_a = ?1 OR person_b = ?1",
        params![source_id],
    )?;
    // An undone merge is a request to keep the two identities separate even
    // if one is later folded into a third profile. The old rows cascade.
    conn.execute(
        "INSERT OR IGNORE INTO people_auto_exclusions(person_a,person_b)
         SELECT min(other, ?2), max(other, ?2)
         FROM (SELECT CASE WHEN person_a=?1 THEN person_b ELSE person_a END AS other
               FROM people_auto_exclusions WHERE person_a=?1 OR person_b=?1)
         WHERE other != ?2",
        params![source_id, target_id],
    )?;
    // File replacements can still be waiting for a new detection pass.
    conn.execute(
        "UPDATE previous_face_choices SET person_id=?2 WHERE person_id=?1",
        params![source_id, target_id],
    )?;
    Ok(())
}

/// Reassigns `face_id` to an existing person (`target_person_id`), a newly created person
/// (`new_person_name`), or unassigns it (`None`/`None`).
///
/// Returns `Ok(None)` if `face_id` does not exist.
pub fn reassign_face(
    conn: &Connection,
    face_id: &str,
    target_person_id: Option<&str>,
    new_person_name: Option<&str>,
    now_ms: i64,
) -> DbResult<Option<ReassignFaceResponse>> {
    Ok(
        reassign_face_returning_old(conn, face_id, target_person_id, new_person_name, now_ms)?
            .map(|(res, _old)| res),
    )
}

/// Reassigns `face_id` and returns `(response, previous_person_id)` so callers can recompute
/// the actual previous person's centroid rather than relying on the request path parameter.
pub fn reassign_face_returning_old(
    conn: &Connection,
    face_id: &str,
    target_person_id: Option<&str>,
    new_person_name: Option<&str>,
    now_ms: i64,
) -> DbResult<Option<(ReassignFaceResponse, Option<String>)>> {
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT person_id FROM faces WHERE id = ?1",
            params![face_id],
            |row| row.get(0),
        )
        .optional()?;

    let Some(old_person_id) = existing else {
        return Ok(None);
    };

    let resolved_person_id = with_savepoint(conn, "reassign_face", || {
        if let Some(old_pid) = old_person_id.as_deref() {
            conn.execute(
                "UPDATE people
                 SET cover_face_id = CASE WHEN cover_face_id = ?3 THEN NULL ELSE cover_face_id END,
                     updated_at_ms = MAX(updated_at_ms+1, ?1)
                 WHERE id = ?2",
                params![now_ms, old_pid, face_id],
            )?;
        }

        if let Some(target_pid) = target_person_id {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM people WHERE id = ?1 LIMIT 1",
                    params![target_pid],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(DbError::NotFound(format!(
                    "target person '{target_pid}' not found"
                )));
            }
            conn.execute(
                "UPDATE faces
                 SET person_id = ?1, assigned_by = 'manual', updated_at_ms = ?2
                 WHERE id = ?3",
                params![target_pid, now_ms, face_id],
            )?;
            if old_person_id.as_deref() != Some(target_pid) {
                touch_profile(conn, target_pid, now_ms)?;
            }
            return Ok(Some(target_pid.to_string()));
        }

        if let Some(raw_name) = new_person_name {
            let trimmed = raw_name.trim();
            if !trimmed.is_empty() {
                let new_person_id = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO people (
                        id, name, is_hidden, is_pinned, cover_face_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 0, 0, ?3, ?4, ?4)",
                    params![new_person_id, trimmed, face_id, now_ms],
                )?;
                conn.execute(
                    "UPDATE faces
                     SET person_id = ?1, assigned_by = 'manual', updated_at_ms = ?2
                     WHERE id = ?3",
                    params![new_person_id, now_ms, face_id],
                )?;
                return Ok(Some(new_person_id));
            }
        }

        // Taken off a person by hand ("not this person"): marked 'manual' so automatic face
        // matching leaves it alone instead of putting it straight back.
        conn.execute(
            "UPDATE faces
             SET person_id = NULL, assigned_by = 'manual', updated_at_ms = ?1
             WHERE id = ?2",
            params![now_ms, face_id],
        )?;
        Ok(None)
    })?;

    Ok(Some((
        ReassignFaceResponse {
            face_id: face_id.to_string(),
            person_id: resolved_person_id,
        },
        old_person_id,
    )))
}

/// Lists detected faces on `asset_id` strictly within `scope` (filtering hidden people for non-admins).
pub fn list_asset_faces(
    conn: &Connection,
    scope: &RbacScope,
    asset_id: &str,
) -> DbResult<Vec<FaceView>> {
    let mut params: Vec<Value> = vec![Value::Text(asset_id.to_string())];
    let rbac_clause = rbac_sql::folder_clause("a", scope, &mut params);
    let hidden_clause = if matches!(scope, RbacScope::AdminAll) {
        ""
    } else {
        "AND (f.person_id IS NULL OR p.is_hidden = 0)"
    };

    let sql = format!(
        "SELECT
            f.id,
            f.asset_id,
            f.person_id,
            p.name,
            f.bbox_x,
            f.bbox_y,
            f.bbox_w,
            f.bbox_h,
            f.det_score,
            f.assigned_by,
            f.quality
         FROM faces f
         JOIN assets a ON a.id = f.asset_id
         LEFT JOIN people p ON p.id = f.person_id
         WHERE f.asset_id = ?1
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0 AND f.ignored=0
           {hidden_clause}
           AND {rbac_clause}
         ORDER BY f.det_score DESC, f.created_at_ms ASC, f.id ASC"
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok(FaceView {
            id: row.get(0)?,
            asset_id: row.get(1)?,
            person_id: row.get(2)?,
            person_name: row.get(3)?,
            bbox_x: row.get(4)?,
            bbox_y: row.get(5)?,
            bbox_w: row.get(6)?,
            bbox_h: row.get(7)?,
            det_score: row.get(8)?,
            assigned_by: row.get(9)?,
            low_quality: row
                .get::<_, Option<f32>>(10)?
                .is_some_and(|quality| quality < truongphoto_core::models::MIN_SEED_FACE_QUALITY),
        })
    })?;

    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Creates a new unnamed person cluster, assigns `face_ids` (`assigned_by = 'auto'`),
/// and stores its L2-normalized centroid in `person_centroids`.
pub fn create_person_for_cluster(
    conn: &Connection,
    face_ids: &[String],
    centroid_blob: &[u8],
    now_ms: i64,
) -> DbResult<String> {
    if face_ids.is_empty() {
        return Err(DbError::InvalidArgument(
            "face_ids must not be empty when creating a cluster".to_string(),
        ));
    }

    let person_id = Uuid::new_v4().to_string();
    with_savepoint(conn, "create_person_for_cluster", || {
        // Pick the highest-quality face in the cluster as the default cover face.
        let mut best_face: Option<(String, f64)> = None;
        for chunk in face_ids.chunks(400) {
            let mut q_params: Vec<Value> = Vec::with_capacity(chunk.len());
            let mut ph = Vec::with_capacity(chunk.len());
            for (idx, fid) in chunk.iter().enumerate() {
                q_params.push(Value::Text(fid.clone()));
                ph.push(format!("?{}", idx + 1));
            }
            let q_sql = format!(
                "SELECT id, COALESCE(quality,0.3)*det_score AS rank FROM faces WHERE id IN ({}) ORDER BY rank DESC, id ASC LIMIT 1",
                ph.join(", ")
            );
            if let Some((fid, score)) = conn
                .query_row(&q_sql, params_from_iter(q_params), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                })
                .optional()?
            {
                if best_face
                    .as_ref()
                    .map(|(_, cur)| score > *cur)
                    .unwrap_or(true)
                {
                    best_face = Some((fid, score));
                }
            }
        }
        let cover_face_id = best_face
            .map(|(id, _)| id)
            .or_else(|| face_ids.first().cloned());

        conn.execute(
            "INSERT INTO people (
                id, name, is_hidden, is_pinned, cover_face_id, created_at_ms, updated_at_ms
             ) VALUES (?1, NULL, 0, 0, ?2, ?3, ?3)",
            params![person_id, cover_face_id, now_ms],
        )?;

        let mut claimed_faces: usize = 0;
        for chunk in face_ids.chunks(400) {
            let mut u_params: Vec<Value> =
                vec![Value::Text(person_id.clone()), Value::Integer(now_ms)];
            let mut ph = Vec::with_capacity(chunk.len());
            for (idx, fid) in chunk.iter().enumerate() {
                u_params.push(Value::Text(fid.clone()));
                ph.push(format!("?{}", idx + 3));
            }
            let u_sql = format!(
                "UPDATE faces
                 SET person_id = ?1, assigned_by = 'auto', updated_at_ms = ?2
                 WHERE id IN ({}) AND person_id IS NULL AND ignored=0 AND assigned_by != 'manual'",
                ph.join(", ")
            );
            claimed_faces += conn.execute(&u_sql, params_from_iter(u_params))?;
        }

        if claimed_faces != face_ids.len() {
            // A partial claim would include someone else's face in the center
            // and could point the new person's cover at a rejected face.
            return Err(DbError::InvalidArgument(
                "Faces changed while grouping. Please refresh.".into(),
            ));
        } else {
            ai::upsert_person_centroid(
                conn,
                &person_id,
                claimed_faces as u64,
                centroid_blob,
                now_ms,
            )?;
        }
        Ok(())
    })?;

    Ok(person_id)
}

#[test]
fn copies_across_folders_count_once_for_grouping_review_and_discovery() -> DbResult<()> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    crate::migrations::run_migrations(&mut db)?;
    db.execute_batch(
        "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
         VALUES ('one','One','/one',1,1),('two','Two','/two',1,1);
         INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES('p',1,1);
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<6)
         INSERT INTO assets(id,folder_id,kind,primary_file_id,capture_at_ms,created_at_ms,updated_at_ms)
         SELECT 'a'||i,CASE WHEN i<=3 THEN 'one' ELSE 'two' END,'photo','file-a'||i,i*5000,1,1 FROM seq;
         INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
                                 file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
         SELECT primary_file_id,id,folder_id,id||'.jpg','primary','image/jpeg','jpg',
                6000,1,printf('%064x',1),1,1 FROM assets;
         INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,vector_id,created_at_ms,updated_at_ms)
         SELECT 'face-'||id,id,0,0,0.4,0.4,0.95,0.9,capture_at_ms/5000,1,1 FROM assets;",
    )?;
    let unassigned = ai::list_unassigned_faces_with_quality(&db)?;
    assert_eq!(unassigned.len(), 6);
    assert!(unassigned
        .iter()
        .all(|r| r.sighting.file == unassigned[0].sighting.file));
    db.execute("UPDATE faces SET person_id='p',assigned_by='auto'", [])?;
    let page = |section| people_page(&db, &RbacScope::AdminAll, section, "", 50, None);
    assert_eq!(page("people")?.total_count, 0);
    assert_eq!(page("recurring")?.total_count, 0);
    assert_eq!(page("discover")?.items[0].face_count, 6);
    assert_eq!(review_examples(&db, "p")?.len(), 1);
    assert_eq!(sample_face_vector_ids_by_person(&db, 24)?["p"].len(), 1);

    // Different primary files with the same size still count separately.
    db.execute(
        "UPDATE asset_files SET partial_blake3=printf('%064x',rowid)",
        [],
    )?;
    assert_eq!(page("people")?.items[0].face_count, 6);
    assert_eq!(sample_face_vector_ids_by_person(&db, 24)?["p"].len(), 6);
    // A loose duplicate, two different stacks, and a copy common to
    // both stacks. The shared file can be the last one read. A restricted
    // viewer must not inherit a link that exists only in a different folder.
    db.execute_batch(
        "UPDATE assets SET stack_group_id=CASE
            WHEN id IN ('a1','a4') THEN 'left'
            WHEN id IN ('a2','a5') THEN 'right' END;
         UPDATE asset_files SET partial_blake3=printf('%064x',CASE
            WHEN asset_id='a2' THEN 2 WHEN asset_id IN ('a4','a5') THEN 4 ELSE 1 END);
         UPDATE faces SET assigned_by='manual' WHERE asset_id='a2';",
    )?;
    assert_eq!(page("recurring")?.total_count, 0);
    assert_eq!(page("discover")?.items[0].face_count, 6);
    assert_eq!(review_examples(&db, "p")?, ["face-a2"]);
    assert_eq!(sample_face_vector_ids_by_person(&db, 24)?["p"], [2]);
    let limited = RbacScope::RestrictedFolders(vec!["one".into()]);
    let recurring = people_page(&db, &limited, "recurring", "", 50, None)?;
    assert_eq!(recurring.items[0].face_count, 3);
    db.execute("UPDATE assets SET is_hidden=1 WHERE id='a5'", [])?;
    assert_eq!(page("recurring")?.items[0].face_count, 5);
    assert_eq!(review_examples(&db, "p")?.len(), 2);
    db.execute("UPDATE assets SET stack_group_id=NULL,is_hidden=0", [])?;

    // Old libraries without usable file information retain per-photo evidence.
    db.execute("UPDATE assets SET primary_file_id=NULL", [])?;
    assert_eq!(page("people")?.total_count, 1);
    Ok(())
}

#[test]
fn both_files_in_a_camera_pair_connect_loose_copies_for_visible_sightings() -> DbResult<()> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    crate::migrations::run_migrations(&mut db)?;
    db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
        VALUES ('one','One','/one',1,1),('two','Two','/two',1,1);
        INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES('p',1,1);
        INSERT INTO assets(id,folder_id,kind,primary_file_id,capture_at_ms,created_at_ms,updated_at_ms)
        VALUES('raw','one','photo','r',1000,1,1),('loose','one','photo','j',6000,1,1),('pair','two','raw_jpg_stack','pr',14000,1,1);
        INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
        VALUES ('r','raw','one','original.cr3','primary','image/x-canon-cr3','cr3',8500,1,printf('%064x',1),1,1),
        ('j','loose','one','original.jpg','primary','image/jpeg','jpg',4000,1,printf('%064x',2),1,1),
        ('pr','pair','two','frame.cr3','raw','image/x-canon-cr3','cr3',8500,1,printf('%064x',1),1,1),
        ('pj','pair','two','frame.jpg','jpeg_companion','image/jpeg','jpg',4000,1,printf('%064x',2),1,1);
        INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,vector_id,created_at_ms,updated_at_ms)
        SELECT 'face-'||id,id,0,0,0.4,0.4,0.95,0.9,rowid,1,1 FROM assets;")?;
    let pending = ai::list_unassigned_faces_with_quality(&db)?;
    assert_eq!(pending.len(), 3);
    assert_eq!(
        independent_sightings(pending.iter().map(|x| &x.sighting)),
        [0]
    );
    assert_eq!(
        independent_sightings(pending.iter().rev().map(|x| &x.sighting)),
        [0]
    );
    db.execute("UPDATE faces SET person_id='p',assigned_by='auto'", [])?;
    db.execute(
        "UPDATE faces SET assigned_by='manual' WHERE asset_id='raw'",
        [],
    )?;
    // Both copies are linked through the pair, but the user's choice is
    // the best sample. All three faces remain on the photo list.
    let page = |section| people_page(&db, &RbacScope::AdminAll, section, "", 50, None);
    assert_eq!(review_examples(&db, "p")?, ["face-raw"]);
    assert_eq!(sample_face_vector_ids_by_person(&db, 24)?["p"], [1]);
    assert_eq!(page("discover")?.items[0].face_count, 3);
    assert_eq!(page("recurring")?.total_count, 0);
    let scope = RbacScope::RestrictedFolders(vec!["one".into()]);
    let restricted = people_page(&db, &scope, "recurring", "", 50, None)?;
    assert_eq!(restricted.items[0].face_count, 2);
    db.execute("UPDATE asset_files SET is_missing=1 WHERE id='pj'", [])?;
    assert_eq!(review_examples(&db, "p")?.len(), 1);
    db.execute(
        "UPDATE asset_files SET partial_blake3=printf('%064x',3),is_missing=0 WHERE id='pj'",
        [],
    )?;
    assert_eq!(review_examples(&db, "p")?.len(), 2);
    assert_eq!(page("recurring")?.items[0].face_count, 3);
    Ok(())
}

#[test]
fn name_lookup_accepts_combining_marks_but_keeps_merge_protection() {
    let input = " ĐU\u{31b}\u{301}C  \t Anh ";
    assert_eq!(person_lookup_key(input), person_lookup_key("Đức Anh"));
    assert_ne!(person_lookup_key("Đức"), person_lookup_key("Đuc"));
    assert_ne!(name_key(Some(input)), name_key(Some("Đức Anh")));
}

#[test]
fn repeated_pages_keep_scoped_counts_cursors_and_covers() -> DbResult<()> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    crate::migrations::run_migrations(&mut db)?;
    db.execute_batch(
       "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
         VALUES('one','First','/one',1,1),('two','Second','/two',1,1);
        WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i<45)
        INSERT INTO people(id,name,is_pinned,is_hidden,created_at_ms,updated_at_ms)
        SELECT 'p'||i,CASE WHEN i%5=0 THEN 'Person '||i END,i%6=0,i%13=0,i%3,1 FROM seq;
        WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i<8)
        INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
        SELECT 'a'||i,CASE WHEN i%2=0 THEN 'one' ELSE 'two' END,'photo',i*4000,1,1 FROM seq;
        INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,created_at_ms,updated_at_ms,ignored)
        SELECT p.id||a.id,a.id,p.id,0,0,0.4,0.4,0.90+CAST(substr(a.id,2) AS INTEGER)*0.01,0.9,1,1,a.id='a8'
        FROM people p CROSS JOIN assets a WHERE CAST(substr(a.id,2) AS INTEGER)<=CAST(substr(p.id,2) AS INTEGER)%8 OR a.id='a8';
        UPDATE people SET cover_face_id=id||'a8';
        INSERT INTO deterministic_photo_meta(asset_id,camera_model) SELECT id,'Phone' FROM assets;
        UPDATE assets SET capture_at_ms=31000 WHERE id='a6';")?;
    let restricted = RbacScope::RestrictedFolders(vec!["two".into()]);
    for scope in [
        &RbacScope::AdminAll,
        &restricted,
        &RbacScope::RestrictedFolders(vec![]),
    ] {
        let index = PeopleOrder::load(&db, scope)?.unwrap();
        for section in ["people", "discover", "recurring", "all", "named"] {
            let mut after = None;
            let mut seen = HashSet::new();
            loop {
                let actual = index.page(&db, scope, section, 3, after.clone())?;
                let direct = people_page(&db, scope, section, "", 3, after)?;
                assert_eq!(
                    serde_json::json!(actual),
                    serde_json::json!(direct),
                    "{section} {scope:?}"
                );
                for item in actual.items {
                    assert!(seen.insert(item.id));
                    assert!(!item.cover_face_id.unwrap().ends_with("a8"));
                }
                if let Some(cursor) = actual.next_cursor {
                    after = Some(serde_json::from_str(&cursor).unwrap());
                } else {
                    assert_eq!(seen.len(), actual.total_count);
                    break;
                }
            }
        }
        assert!(index.page(&db, scope, "hidden", 3, None).is_err());
        if scope != &RbacScope::AdminAll {
            assert!(index
                .page(&db, &RbacScope::AdminAll, "all", 10, None)
                .is_err());
        }
    }
    assert!(!PeopleOrder::supports("people", "Sam"));
    assert!(!PeopleOrder::supports("exact_all", ""));
    Ok(())
}

#[test]
fn weak_faces_remain_available_for_review_but_ignored_faces_stay_out() -> DbResult<()> {
    let mut db = Connection::open_in_memory()?;
    crate::migrations::run_migrations(&mut db)?;
    db.execute_batch(
        "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
         VALUES('f','First','/f',1,1);
         INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
         VALUES('a','f','photo',1,1,1);
         INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,ignored,created_at_ms,updated_at_ms)
         VALUES('strong','a',0,0,0.3,0.3,0.95,0.30,0,1,1),
               ('weak','a',0.4,0,0.1,0.1,0.94,0.12,0,1,1),
               ('ignored','a',0.8,0,0.1,0.1,0.9,0.1,1,1,1);",
    )?;
    let visible = list_asset_faces(&db, &RbacScope::AdminAll, "a")?;
    assert_eq!(visible.len(), 2);
    assert_eq!(visible[0].id, "strong");
    assert!(!visible[0].low_quality);
    assert_eq!(visible[1].id, "weak");
    assert!(visible[1].low_quality);
    assert!(list_asset_faces(&db, &RbacScope::RestrictedFolders(vec![]), "a")?.is_empty());
    Ok(())
}

#[test]
fn camera_bursts_keep_small_profiles_in_discover_without_losing_faces() -> DbResult<()> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    crate::migrations::run_migrations(&mut db)?;
    db.execute_batch(
        "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
         VALUES('one','First','/one',1,1),('two','Second','/two',1,1);
         INSERT INTO people(id,created_at_ms,updated_at_ms) VALUES('p',1,1);
         WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i<7)
         INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
         SELECT 'a'||i,CASE WHEN i=7 THEN 'two' ELSE 'one' END,'photo',i*2000,1,1 FROM seq;
         INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,quality,created_at_ms,updated_at_ms)
         SELECT 'face-'||id,id,'p',0,0,0.4,0.4,0.95,0.9,1,1 FROM assets;
         INSERT INTO deterministic_photo_meta(asset_id,camera_model) SELECT id,'Phone' FROM assets;"
    )?;
    let page = |section| people_page(&db, &RbacScope::AdminAll, section, "", 50, None);
    assert_eq!(page("people")?.total_count, 0);
    assert_eq!(page("recurring")?.total_count, 0);
    assert_eq!(page("discover")?.items[0].face_count, 8);
    // A different camera, even at the same time, is an independent appearance.
    db.execute(
        "UPDATE deterministic_photo_meta SET camera_model='Other' WHERE asset_id='a7'",
        [],
    )?;
    assert_eq!(page("recurring")?.total_count, 1);
    assert_eq!(review_examples(&db, "p")?.len(), 2);
    // A stack with conflicting metadata still counts once but does
    // not erase an appearance by borrowing an arbitrary camera.
    db.execute(
        "UPDATE assets SET stack_group_id='s',capture_at_ms=12000 WHERE id IN ('a6','a7')",
        [],
    )?;
    assert_eq!(page("recurring")?.total_count, 1);
    assert_eq!(review_examples(&db, "p")?.len(), 2);
    let limited = RbacScope::RestrictedFolders(vec!["one".into()]);
    assert_eq!(
        people_page(&db, &limited, "recurring", "", 50, None)?.total_count,
        0
    );
    db.execute("UPDATE assets SET deleted_at_ms=2 WHERE id='a7'", [])?;
    assert_eq!(page("recurring")?.total_count, 0);
    db.execute("UPDATE people SET is_pinned=1", [])?;
    assert_eq!(page("people")?.items[0].face_count, 7);
    db.execute("UPDATE people SET is_pinned=0,name='Ann'", [])?;
    assert_eq!(page("people")?.total_count, 1);
    db.execute("UPDATE people SET name=NULL", [])?;
    db.execute("UPDATE assets SET capture_at_ms=capture_at_ms/2*3", [])?;
    assert_eq!(page("people")?.total_count, 1);
    db.execute("UPDATE deterministic_photo_meta SET camera_model='  '", [])?;
    db.execute("UPDATE assets SET capture_at_ms=1", [])?;
    assert_eq!(page("people")?.total_count, 1);
    Ok(())
}

#[test]
fn continuous_camera_bursts_vote_once_even_when_the_middle_shots_rank_last() {
    let ranked = [
        ("raw", Some("Phone"), 0),
        ("end", Some("Phone"), 6000),
        ("raw", Some("Phone"), 10000),
        ("alt", Some("Other"), 1),
        ("later", Some("Phone"), 9000),
        ("mid2", Some("Phone"), 4000),
        ("mid1", Some("Phone"), 2000),
        ("unknown", None, 2000),
    ];
    let ranked = ranked.map(|(file, camera, captured)| FaceSighting {
        file: file.into(),
        companion: None,
        stack: None,
        camera: camera.map(Into::into),
        captured,
    });
    assert_eq!(independent_sightings(ranked.iter()), [0, 3, 4, 7]);
}

/// One profile at a time. We keep only small row descriptors while grouping
/// bursts, never the decoded 512-dimensional vectors.
#[derive(Default)]
struct RankedFaces<T> {
    rows: Vec<(T, FaceSighting)>,
}

impl<T: Clone> RankedFaces<T> {
    fn best(&self, limit: usize) -> Vec<T> {
        independent_sightings(self.rows.iter().map(|(_, source)| source))
            .into_iter()
            .take(limit)
            .map(|rank| self.rows[rank].0.clone())
            .collect()
    }
}

/// Choose examples using the same independent sources as merge voting.
pub fn review_examples(conn: &Connection, person_id: &str) -> DbResult<Vec<String>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT f.id, {FACE_SOURCE_SQL}
         FROM faces f JOIN assets a ON a.id=f.asset_id
         {FACE_SOURCE_JOINS}
         WHERE f.person_id=?1 AND f.ignored=0 AND a.is_hidden=0 AND a.deleted_at_ms IS NULL
         ORDER BY (f.assigned_by='manual') DESC, COALESCE(f.quality,0.3)*f.det_score DESC, f.id",
    ))?;
    let mut samples = RankedFaces::<String>::default();
    let mut rows = stmt.query([person_id])?;
    while let Some(row) = rows.next()? {
        samples
            .rows
            .push((row.get(0)?, FaceSighting::from_row(row, 1)?));
    }
    Ok(samples.best(5))
}

/// Up to `per_person` face vector ids for every person (visible photos only), best-quality
/// faces first, keyed by person id.
pub fn sample_face_vector_ids_by_person(
    conn: &Connection,
    per_person: usize,
) -> DbResult<std::collections::HashMap<String, Vec<u32>>> {
    sample_face_vector_ids_for(conn, per_person, None)
}

pub fn sample_face_vector_ids_for(
    conn: &Connection,
    per_person: usize,
    people: Option<&[String]>,
) -> DbResult<std::collections::HashMap<String, Vec<u32>>> {
    if people.is_some_and(<[String]>::is_empty) {
        return Ok(Default::default());
    }
    let filter = if people.is_some() {
        "AND f.person_id IN (SELECT value FROM json_each(?1))"
    } else {
        ""
    };
    let args = people.map(serde_json::to_string).transpose()?;
    let mut stmt=conn.prepare(&format!(
        "SELECT f.person_id,COALESCE(fe.vector_id,f.vector_id) AS vid,{FACE_SOURCE_SQL}
         FROM faces f JOIN assets a ON a.id=f.asset_id
         {FACE_SOURCE_JOINS}
         LEFT JOIN face_embeddings fe ON fe.face_id=f.id
         WHERE f.person_id IS NOT NULL AND f.ignored=0 {filter}
           AND (f.assigned_by='manual' OR COALESCE(f.quality,0.3)>=0.3)
           AND a.deleted_at_ms IS NULL AND a.is_hidden=0
           AND COALESCE(fe.vector_id,f.vector_id) IS NOT NULL
         ORDER BY f.person_id,(f.assigned_by='manual') DESC,COALESCE(f.quality,0.3) DESC, f.det_score DESC, vid ASC"))?;
    let mut out = std::collections::HashMap::new();
    let mut last_person: Option<String> = None;
    let mut samples = RankedFaces::<u32>::default();
    let mut rows = stmt.query(params_from_iter(args))?;
    while let Some(row) = rows.next()? {
        let person = row.get_ref(0)?.as_str().map_err(|e| to_sql_err(e, 0))?;
        let vid: i64 = row.get(1)?;
        let Ok(vid) = u32::try_from(vid) else {
            continue;
        };
        if last_person.as_deref() != Some(person) {
            if let Some(id) = last_person.replace(person.to_owned()) {
                out.insert(id, samples.best(per_person));
                samples.rows.clear();
            }
        }
        samples.rows.push((vid, FaceSighting::from_row(row, 2)?));
    }
    if let Some(id) = last_person {
        out.insert(id, samples.best(per_person));
    }
    Ok(out)
}

/// Snapshot-local photo ordinals. A group portrait needs one entry per
/// participant, without enumerating or cloning every pair of profile IDs.
#[derive(Clone, Default)]
pub struct ProfilePhotos {
    pub assets: roaring::RoaringBitmap,
    pub repeated: roaring::RoaringBitmap,
}

impl ProfilePhotos {
    fn record(&mut self, photo: u32) {
        if !self.assets.insert(photo) {
            self.repeated.insert(photo);
        }
    }
}

/// Only compare ordinals produced by the same call. Repeated assignments
/// flag a possibly mixed identity without inflating its shared-photo count.
/// Visible photos only, for shared counts and profile diagnostics.
pub fn profile_photos(
    conn: &Connection,
) -> DbResult<std::collections::HashMap<String, ProfilePhotos>> {
    photo_ordinals(conn, false)
}

/// Use these only as a veto when considering a merge. Two people can be
/// seen together in a hidden or trashed photo. Restoring that photo must
/// not assign the same person twice. Do not use these for visible counts.
pub fn merge_veto_photos(
    conn: &Connection,
) -> DbResult<std::collections::HashMap<String, ProfilePhotos>> {
    photo_ordinals(conn, true)
}

fn photo_ordinals(
    conn: &Connection,
    include_inactive: bool,
) -> DbResult<std::collections::HashMap<String, ProfilePhotos>> {
    let mut stmt = conn.prepare(if include_inactive {
        "SELECT f.asset_id, f.person_id FROM faces f
         WHERE f.person_id IS NOT NULL AND f.ignored=0 ORDER BY f.asset_id"
    } else {
        "SELECT f.asset_id, f.person_id FROM faces f JOIN assets a ON a.id=f.asset_id
         WHERE f.person_id IS NOT NULL AND f.ignored=0
           AND a.deleted_at_ms IS NULL AND a.is_hidden=0 ORDER BY f.asset_id"
    })?;
    let mut rows = stmt.query([])?;
    let mut profiles = std::collections::HashMap::<String, ProfilePhotos>::new();
    let mut current_asset = String::new();
    let mut photo = 0u32;
    while let Some(row) = rows.next()? {
        let asset_id = row.get_ref(0)?.as_str().map_err(|e| to_sql_err(e, 0))?;
        if current_asset != asset_id {
            photo = photo.checked_add(1).ok_or_else(|| {
                DbError::InvalidArgument("Too many photos for one face review.".into())
            })?;
            current_asset.clear();
            current_asset.push_str(asset_id);
        }
        let person_id = row.get_ref(1)?.as_str().map_err(|e| to_sql_err(e, 1))?;
        if let Some(profile) = profiles.get_mut(person_id) {
            profile.record(photo);
        } else {
            let mut profile = ProfilePhotos::default();
            profile.record(photo);
            profiles.insert(person_id.to_owned(), profile);
        }
    }
    Ok(profiles)
}

/// Like [`list_face_vector_ids_for_person`], with each face's quality (`None` for faces from
/// before quality scoring).
pub fn list_face_vector_ids_with_quality_for_person(
    conn: &Connection,
    person_id: &str,
) -> DbResult<Vec<(u32, Option<f32>)>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(fe.vector_id, f.vector_id) AS vid, f.quality
         FROM faces f
         JOIN assets a ON a.id = f.asset_id
         LEFT JOIN face_embeddings fe ON fe.face_id = f.id
         WHERE f.person_id = ?1 AND f.ignored = 0
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND COALESCE(fe.vector_id, f.vector_id) IS NOT NULL
         ORDER BY vid ASC",
    )?;
    let rows = stmt.query_map(params![person_id], |row| {
        let vid: i64 = row.get(0)?;
        let quality: Option<f64> = row.get(1)?;
        Ok((
            u32::try_from(vid).map_err(|e| to_sql_err(e, 0))?,
            quality.map(|q| q as f32),
        ))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Lists all face embedding `vector_id`s belonging to `person_id` on active, non-deleted assets.
pub fn list_face_vector_ids_for_person(conn: &Connection, person_id: &str) -> DbResult<Vec<u32>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(fe.vector_id, f.vector_id) AS vid
         FROM faces f
         JOIN assets a ON a.id = f.asset_id
         LEFT JOIN face_embeddings fe ON fe.face_id = f.id
         WHERE f.person_id = ?1
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND COALESCE(fe.vector_id, f.vector_id) IS NOT NULL
         ORDER BY vid ASC",
    )?;
    let rows = stmt.query_map(params![person_id], |row| {
        let vid: i64 = row.get(0)?;
        u32::try_from(vid).map_err(|e| to_sql_err(e, 0))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Only an unreviewed, visible face may be attached automatically. A close
/// match to a hidden profile neither creates a duplicate nor edits that profile.
pub fn attach_automatic_match(
    db: &Connection,
    face_id: &str,
    person_id: &str,
    now: i64,
) -> DbResult<bool> {
    let mut statement = db.prepare_cached(
        "UPDATE faces SET person_id=?1,assigned_by='auto',updated_at_ms=?3
         WHERE id=?2 AND person_id IS NULL AND assigned_by!='manual' AND ignored=0
           AND EXISTS (SELECT 1 FROM people WHERE id=?1 AND is_hidden=0)
           AND EXISTS (SELECT 1 FROM assets a WHERE a.id=faces.asset_id AND a.deleted_at_ms IS NULL AND a.is_hidden=0)
           AND NOT EXISTS (SELECT 1 FROM faces same WHERE same.asset_id=faces.asset_id AND same.person_id=?1)"
    )?;
    Ok(statement.execute(params![person_id, face_id, now])? == 1)
}
