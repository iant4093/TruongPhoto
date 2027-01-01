use crate::error::{DbError, DbResult};
use crate::rbac_sql;
use crate::repo::assets::{row_to_asset_summary, ASSET_SUMMARY_COLUMNS};
use crate::repo::{now_ms, to_sql_err, with_savepoint};
use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension};
use std::collections::HashSet;
use truongphoto_core::models::{
    AlbumDetail, AlbumGrid, AlbumPermission, AlbumSharePermission, AlbumShareView, AlbumSortOrder,
    AlbumSummary, AssetSummary, ShareableUser,
};
use truongphoto_core::rbac::{RbacScope, Role};

fn cover_version(
    conn: &Connection,
    scope: &RbacScope,
    cover: Option<&str>,
) -> DbResult<Option<i64>> {
    let mut version = None;
    if let Some(id) = cover {
        crate::repo::assets::fill_cover_versions(conn, scope, std::iter::once((id, &mut version)))?;
    }
    Ok(version)
}

/// Lists albums owned by `user_id` or shared with `user_id`, with counts and cover assets
/// strictly scoped to `scope`.
pub fn list_albums(
    conn: &Connection,
    user_id: &str,
    scope: &RbacScope,
) -> DbResult<Vec<AlbumSummary>> {
    list_albums_filtered(conn, user_id, scope, false)
}

/// The add-to-album dialog has the same scope as the main list, but omits view-only shares.
/// Each write still checks the current role, share and photo permissions independently.
pub fn list_albums_filtered(
    conn: &Connection,
    user_id: &str,
    scope: &RbacScope,
    writable: bool,
) -> DbResult<Vec<AlbumSummary>> {
    let share_filter = if writable && !matches!(scope, RbacScope::AdminAll) {
        "AND s.permission = 'contribute'"
    } else {
        ""
    };
    let mut params: Vec<Value> = vec![Value::Text(user_id.to_string())];
    let cover_clause = rbac_sql::folder_clause("ca", scope, &mut params);
    let count_clause = rbac_sql::folder_clause("a", scope, &mut params);
    let fallback_clause = rbac_sql::folder_clause("fa", scope, &mut params);

    let sql = format!(
        "SELECT
            al.id,
            al.owner_user_id,
            al.title,
            al.description,
            CASE
                WHEN al.cover_asset_id IS NOT NULL AND EXISTS (
                    SELECT 1
                    FROM assets ca
                    WHERE ca.id = al.cover_asset_id
                      AND ca.deleted_at_ms IS NULL
                      AND ca.is_hidden = 0
                      AND {cover_clause}
                ) THEN al.cover_asset_id
                -- No usable chosen cover (none, trashed, hidden or outside this person's
                -- folders): show the album's first photo they can see.
                ELSE (
                    SELECT fa.id
                    FROM album_assets faa
                    JOIN assets fa ON fa.id = faa.asset_id
                    WHERE faa.album_id = al.id
                      AND fa.deleted_at_ms IS NULL
                      AND fa.is_hidden = 0
                      AND {fallback_clause}
                    ORDER BY faa.position ASC, faa.added_at_ms ASC
                    LIMIT 1
                )
            END AS effective_cover_asset_id,
            al.sort_order,
            (
                SELECT COUNT(*)
                FROM album_assets aa
                JOIN assets a ON a.id = aa.asset_id
                WHERE aa.album_id = al.id
                  AND a.deleted_at_ms IS NULL
                  AND a.is_hidden = 0
                  AND {count_clause}
            ) AS asset_count,
            al.created_at_ms,
            al.updated_at_ms
         FROM albums al
         WHERE al.owner_user_id = ?1
            OR EXISTS (
                SELECT 1
                FROM album_shares s
                WHERE s.album_id = al.id
                  AND s.shared_with_user_id = ?1
                  {share_filter}
            )
         ORDER BY al.updated_at_ms DESC, al.id ASC"
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        let count: i64 = row.get(6)?;
        Ok(AlbumSummary {
            id: row.get(0)?,
            owner_user_id: row.get(1)?,
            title: row.get(2)?,
            description: row.get(3)?,
            cover_asset_id: row.get(4)?,
            cover_thumb_v: None,
            sort_order: row.get(5)?,
            asset_count: u64::try_from(count).unwrap_or(0),
            created_at_ms: row.get(7)?,
            updated_at_ms: row.get(8)?,
        })
    })?;

    let mut albums = rows.collect::<Result<Vec<_>, _>>()?;
    crate::repo::assets::fill_cover_versions(
        conn,
        scope,
        albums
            .iter_mut()
            .filter_map(|album| Some((album.cover_asset_id.as_deref()?, &mut album.cover_thumb_v))),
    )?;
    Ok(albums)
}

/// Resolves the caller's effective permission on `album_id`, or `None` if no access / missing.
pub fn get_user_album_permission(
    conn: &Connection,
    album_id: &str,
    user_id: &str,
    role: Role,
) -> DbResult<Option<AlbumPermission>> {
    let owner_user_id: Option<String> = conn
        .query_row(
            "SELECT owner_user_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(owner_user_id) = owner_user_id else {
        return Ok(None);
    };

    if owner_user_id == user_id {
        return Ok(Some(AlbumPermission::Owner));
    }
    if role.is_admin() {
        return Ok(Some(AlbumPermission::Admin));
    }

    let share_perm: Option<String> = conn
        .query_row(
            "SELECT permission
             FROM album_shares
             WHERE album_id = ?1 AND shared_with_user_id = ?2",
            params![album_id, user_id],
            |row| row.get(0),
        )
        .optional()?;

    match share_perm.as_deref() {
        Some("contribute") => Ok(Some(AlbumPermission::Contribute)),
        Some("view") => Ok(Some(AlbumPermission::View)),
        Some(other) => Err(DbError::InvalidArgument(format!(
            "unknown album_shares.permission: {other}"
        ))),
        None => Ok(None),
    }
}

fn filter_allowed_asset_ids(
    conn: &Connection,
    asset_ids: &[String],
    scope: &RbacScope,
) -> DbResult<Vec<String>> {
    if asset_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen = HashSet::with_capacity(asset_ids.len());
    let mut ordered_unique = Vec::with_capacity(asset_ids.len());
    for id in asset_ids {
        if seen.insert(id.as_str()) {
            ordered_unique.push(id.clone());
        }
    }

    const CHUNK_SIZE: usize = 400;
    let mut allowed_set: HashSet<String> = HashSet::with_capacity(ordered_unique.len());
    for chunk in ordered_unique.chunks(CHUNK_SIZE) {
        let mut params: Vec<Value> = Vec::with_capacity(chunk.len());
        let mut placeholders = Vec::with_capacity(chunk.len());
        for (idx, id) in chunk.iter().enumerate() {
            params.push(Value::Text(id.clone()));
            placeholders.push(format!("?{}", idx + 1));
        }
        let rbac_clause = rbac_sql::folder_clause("a", scope, &mut params);
        let sql = format!(
            "SELECT a.id
             FROM assets a
             WHERE a.id IN ({})
               AND a.deleted_at_ms IS NULL
               AND a.is_hidden = 0
               AND {rbac_clause}",
            placeholders.join(", ")
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |row| row.get::<_, String>(0))?;
        for r in rows {
            allowed_set.insert(r?);
        }
    }

    Ok(ordered_unique
        .into_iter()
        .filter(|id| allowed_set.contains(id))
        .collect())
}

/// Creates a new album owned by `owner_user_id` and attaches any allowed `asset_ids`.
pub fn create_album(
    conn: &Connection,
    owner_user_id: &str,
    title: &str,
    description: Option<&str>,
    asset_ids: &[String],
    scope: &RbacScope,
) -> DbResult<AlbumSummary> {
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err(DbError::InvalidArgument(
            "album title must not be empty".to_string(),
        ));
    }

    let allowed_ids = filter_allowed_asset_ids(conn, asset_ids, scope)?;
    let album_id = uuid::Uuid::new_v4().to_string();
    let cover_asset_id = allowed_ids.first().cloned();
    let cover_thumb_v = cover_version(conn, scope, cover_asset_id.as_deref())?;
    let ts = now_ms();
    let desc_owned = description.map(str::trim).filter(|s| !s.is_empty());

    with_savepoint(conn, "create_album", || {
        conn.execute(
            "INSERT INTO albums (
                id, owner_user_id, title, description, cover_asset_id,
                sort_order, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'capture_desc', ?6, ?6)",
            params![
                album_id,
                owner_user_id,
                trimmed_title,
                desc_owned,
                cover_asset_id,
                ts,
            ],
        )?;

        let mut stmt = conn.prepare(
            "INSERT INTO album_assets (album_id, asset_id, position, added_by, added_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (pos, asset_id) in allowed_ids.iter().enumerate() {
            stmt.execute(params![album_id, asset_id, pos as i64, owner_user_id, ts,])?;
        }
        Ok(())
    })?;

    Ok(AlbumSummary {
        id: album_id,
        owner_user_id: owner_user_id.to_string(),
        title: trimmed_title.to_string(),
        description: desc_owned.map(ToString::to_string),
        cover_asset_id,
        cover_thumb_v,
        sort_order: AlbumSortOrder::CaptureDesc.as_str().to_string(),
        asset_count: allowed_ids.len() as u64,
        created_at_ms: ts,
        updated_at_ms: ts,
    })
}

fn list_album_shares(conn: &Connection, album_id: &str) -> DbResult<Vec<AlbumShareView>> {
    let mut stmt = conn.prepare(
        "SELECT s.shared_with_user_id, u.display_name, u.avatar_color, s.permission
         FROM album_shares s
         JOIN users u ON u.id = s.shared_with_user_id
         WHERE s.album_id = ?1
           AND u.disabled_at_ms IS NULL
         ORDER BY u.display_name COLLATE NOCASE ASC, u.id ASC",
    )?;
    let rows = stmt.query_map(params![album_id], |row| {
        let perm_str: String = row.get(3)?;
        let permission = perm_str
            .parse::<AlbumSharePermission>()
            .map_err(|e| to_sql_err(e, 3))?;
        Ok(AlbumShareView {
            user_id: row.get(0)?,
            display_name: row.get(1)?,
            avatar_color: row.get(2)?,
            permission,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

struct AlbumHeader {
    album: AlbumSummary,
    permission: AlbumPermission,
    shares: Vec<AlbumShareView>,
}

fn album_header(
    conn: &Connection,
    album_id: &str,
    user_id: &str,
    role: Role,
    scope: &RbacScope,
) -> DbResult<Option<AlbumHeader>> {
    let Some(permission) = get_user_album_permission(conn, album_id, user_id, role)? else {
        return Ok(None);
    };

    let mut summary_params: Vec<Value> = vec![Value::Text(album_id.to_string())];
    let cover_clause = rbac_sql::folder_clause("ca", scope, &mut summary_params);
    let fallback_clause = rbac_sql::folder_clause("fa", scope, &mut summary_params);
    let summary_sql = format!(
        "SELECT
            al.id,
            al.owner_user_id,
            al.title,
            al.description,
            CASE
                WHEN al.cover_asset_id IS NOT NULL AND EXISTS (
                    SELECT 1
                    FROM assets ca
                    WHERE ca.id = al.cover_asset_id
                      AND ca.deleted_at_ms IS NULL
                      AND ca.is_hidden = 0
                      AND {cover_clause}
                ) THEN al.cover_asset_id
                -- No usable chosen cover (none, trashed, hidden or outside this person's
                -- folders): show the album's first photo they can see.
                ELSE (
                    SELECT fa.id
                    FROM album_assets faa
                    JOIN assets fa ON fa.id = faa.asset_id
                    WHERE faa.album_id = al.id
                      AND fa.deleted_at_ms IS NULL
                      AND fa.is_hidden = 0
                      AND {fallback_clause}
                    ORDER BY faa.position ASC, faa.added_at_ms ASC
                    LIMIT 1
                )
            END AS effective_cover_asset_id,
            al.sort_order,
            al.created_at_ms,
            al.updated_at_ms
         FROM albums al
         WHERE al.id = ?1"
    );

    let Some(mut album) = conn
        .query_row(&summary_sql, params_from_iter(summary_params), |row| {
            Ok(AlbumSummary {
                id: row.get(0)?,
                owner_user_id: row.get(1)?,
                title: row.get(2)?,
                description: row.get(3)?,
                cover_asset_id: row.get(4)?,
                cover_thumb_v: None,
                sort_order: row.get(5)?,
                asset_count: 0,
                created_at_ms: row.get(6)?,
                updated_at_ms: row.get(7)?,
            })
        })
        .optional()?
    else {
        return Ok(None);
    };

    album.cover_thumb_v = cover_version(conn, scope, album.cover_asset_id.as_deref())?;
    let shares = if permission == AlbumPermission::View {
        Vec::new()
    } else {
        list_album_shares(conn, album_id)?
    };

    Ok(Some(AlbumHeader {
        album,
        permission,
        shares,
    }))
}

/// Fetches full album details with assets strictly filtered by caller's `RbacScope`.
pub fn get_album_detail(
    conn: &Connection,
    album_id: &str,
    user_id: &str,
    role: Role,
    scope: &RbacScope,
) -> DbResult<Option<AlbumDetail>> {
    let Some(AlbumHeader {
        mut album,
        permission,
        shares,
    }) = album_header(conn, album_id, user_id, role, scope)?
    else {
        return Ok(None);
    };

    let order_by = match album.sort_order.as_str() {
        "capture_asc" => "v.effective_capture_at_ms ASC, v.id ASC",
        "added_desc" => "aa.added_at_ms DESC, v.id DESC",
        "custom" => "aa.position ASC, aa.added_at_ms ASC, v.id ASC",
        _ => "v.effective_capture_at_ms DESC, v.id DESC",
    };

    let mut asset_params: Vec<Value> = vec![Value::Text(album_id.to_string())];
    let asset_clause = rbac_sql::folder_clause("v", scope, &mut asset_params);
    let assets_sql = format!(
        "SELECT {ASSET_SUMMARY_COLUMNS}
         FROM album_assets aa
         JOIN v_assets_effective v ON v.id = aa.asset_id
         WHERE aa.album_id = ?1
           AND v.deleted_at_ms IS NULL
           AND v.is_hidden = 0
           AND {asset_clause}
         ORDER BY {order_by}"
    );

    let mut stmt = conn.prepare(&assets_sql)?;
    let assets: Vec<AssetSummary> = stmt
        .query_map(params_from_iter(asset_params), row_to_asset_summary)?
        .collect::<Result<Vec<_>, _>>()?;

    album.asset_count = assets.len() as u64;
    Ok(Some(AlbumDetail {
        album,
        permission,
        assets,
        shares,
    }))
}

/// Same visibility, shares, count and order as the full detail view, without hydrating
/// complete per-photo metadata just to draw the grid.
pub fn get_album_grid(
    conn: &Connection,
    album_id: &str,
    user_id: &str,
    role: Role,
    scope: &RbacScope,
) -> DbResult<Option<AlbumGrid>> {
    let Some(AlbumHeader {
        mut album,
        permission,
        shares,
    }) = album_header(conn, album_id, user_id, role, scope)?
    else {
        return Ok(None);
    };
    let layout = super::assets::album_layout(conn, scope, album_id, &album.sort_order)?;
    album.asset_count = layout.total_count;
    Ok(Some(AlbumGrid {
        album,
        permission,
        layout,
        shares,
    }))
}

struct ExistingAlbumRow {
    owner_user_id: String,
    title: String,
    description: Option<String>,
    cover_asset_id: Option<String>,
    sort_order: String,
    created_at_ms: i64,
}

/// Updates mutable fields on an album (`title`, `description`, `cover_asset_id`, `sort_order`),
/// enforcing `scope` on cover asset validation and returned cover/counts.
pub fn update_album(
    conn: &Connection,
    album_id: &str,
    title: Option<&str>,
    description: Option<&str>,
    cover_asset_id: Option<&str>,
    sort_order: Option<AlbumSortOrder>,
    scope: &RbacScope,
) -> DbResult<Option<AlbumSummary>> {
    let existing: Option<ExistingAlbumRow> = conn
        .query_row(
            "SELECT owner_user_id, title, description, cover_asset_id, sort_order, created_at_ms
             FROM albums
             WHERE id = ?1",
            params![album_id],
            |row| {
                Ok(ExistingAlbumRow {
                    owner_user_id: row.get(0)?,
                    title: row.get(1)?,
                    description: row.get(2)?,
                    cover_asset_id: row.get(3)?,
                    sort_order: row.get(4)?,
                    created_at_ms: row.get(5)?,
                })
            },
        )
        .optional()?;

    let Some(ExistingAlbumRow {
        owner_user_id,
        title: cur_title,
        description: cur_desc,
        cover_asset_id: cur_cover,
        sort_order: cur_sort_order,
        created_at_ms,
    }) = existing
    else {
        return Ok(None);
    };

    let new_title = match title {
        Some(t) => {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return Err(DbError::InvalidArgument(
                    "album title must not be empty".to_string(),
                ));
            }
            trimmed.to_string()
        }
        None => cur_title,
    };

    let new_desc = match description {
        Some(d) => {
            let trimmed = d.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => cur_desc,
    };

    let new_cover = match cover_asset_id {
        Some(c) => {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                None
            } else {
                let mut cover_params: Vec<Value> = vec![Value::Text(trimmed.to_string())];
                let rbac_clause = rbac_sql::folder_clause("a", scope, &mut cover_params);
                let cover_sql = format!(
                    "SELECT 1 FROM assets a WHERE a.id = ?1 AND a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {rbac_clause}"
                );
                let exists: Option<i64> = conn
                    .query_row(&cover_sql, params_from_iter(cover_params), |row| row.get(0))
                    .optional()?;
                if exists.is_none() {
                    return Err(DbError::NotFound(format!(
                        "cover asset not found: {trimmed}"
                    )));
                }
                Some(trimmed.to_string())
            }
        }
        None => cur_cover,
    };

    let new_sort_order = sort_order
        .map(|s| s.as_str().to_string())
        .unwrap_or(cur_sort_order);
    let ts = now_ms();

    conn.execute(
        "UPDATE albums
         SET title = ?1,
             description = ?2,
             cover_asset_id = ?3,
             sort_order = ?4,
             updated_at_ms = ?5
         WHERE id = ?6",
        params![new_title, new_desc, new_cover, new_sort_order, ts, album_id],
    )?;

    let mut count_params: Vec<Value> = vec![Value::Text(album_id.to_string())];
    let count_rbac = rbac_sql::folder_clause("a", scope, &mut count_params);
    let count_sql = format!(
        "SELECT COUNT(*)
         FROM album_assets aa
         JOIN assets a ON a.id = aa.asset_id
         WHERE aa.album_id = ?1
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND {count_rbac}"
    );
    let asset_count: i64 =
        conn.query_row(&count_sql, params_from_iter(count_params), |row| row.get(0))?;

    let visible_cover = match new_cover.as_deref() {
        Some(cid) => {
            let mut vc_params: Vec<Value> = vec![Value::Text(cid.to_string())];
            let vc_rbac = rbac_sql::folder_clause("a", scope, &mut vc_params);
            let vc_sql = format!(
                "SELECT 1 FROM assets a WHERE a.id = ?1 AND a.deleted_at_ms IS NULL AND a.is_hidden = 0 AND {vc_rbac}"
            );
            let ok: Option<i64> = conn
                .query_row(&vc_sql, params_from_iter(vc_params), |row| row.get(0))
                .optional()?;
            if ok.is_some() {
                Some(cid.to_string())
            } else {
                None
            }
        }
        None => None,
    };

    Ok(Some(AlbumSummary {
        id: album_id.to_string(),
        owner_user_id,
        title: new_title,
        description: new_desc,
        cover_thumb_v: cover_version(conn, scope, visible_cover.as_deref())?,
        cover_asset_id: visible_cover,
        sort_order: new_sort_order,
        asset_count: u64::try_from(asset_count).unwrap_or(0),
        created_at_ms,
        updated_at_ms: ts,
    }))
}

/// Deletes an album by ID, returning true if a row was removed.
pub fn delete_album(conn: &Connection, album_id: &str) -> DbResult<bool> {
    let affected = conn.execute("DELETE FROM albums WHERE id = ?1", params![album_id])?;
    Ok(affected > 0)
}

/// Adds allowed, non-deleted assets to an album and returns the number of newly added entries.
pub fn add_album_assets(
    conn: &Connection,
    album_id: &str,
    actor_user_id: &str,
    asset_ids: &[String],
    scope: &RbacScope,
) -> DbResult<usize> {
    let existing_cover: Option<Option<String>> = conn
        .query_row(
            "SELECT cover_asset_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current_cover) = existing_cover else {
        return Err(DbError::NotFound(format!("album not found: {album_id}")));
    };

    let allowed = filter_allowed_asset_ids(conn, asset_ids, scope)?;
    if allowed.is_empty() {
        return Ok(0);
    }

    let ts = now_ms();
    with_savepoint(conn, "add_album_assets", || {
        let max_pos: i64 = conn.query_row(
            "SELECT COALESCE(MAX(position), -1) FROM album_assets WHERE album_id = ?1",
            params![album_id],
            |row| row.get(0),
        )?;

        let mut added = 0usize;
        let mut stmt = conn.prepare(
            "INSERT OR IGNORE INTO album_assets (album_id, asset_id, position, added_by, added_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (idx, asset_id) in allowed.iter().enumerate() {
            let changed = stmt.execute(params![
                album_id,
                asset_id,
                max_pos + 1 + idx as i64,
                actor_user_id,
                ts,
            ])?;
            added += changed;
        }
        drop(stmt);

        if current_cover.is_none() {
            if let Some(first) = allowed.first() {
                conn.execute(
                    "UPDATE albums SET cover_asset_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![first, ts, album_id],
                )?;
            }
        } else if added > 0 {
            conn.execute(
                "UPDATE albums SET updated_at_ms = ?1 WHERE id = ?2",
                params![ts, album_id],
            )?;
        }

        Ok(added)
    })
}

/// Removes RBAC-visible assets from an album and returns the number of removed rows.
pub fn remove_album_assets(
    conn: &Connection,
    album_id: &str,
    asset_ids: &[String],
    scope: &RbacScope,
) -> DbResult<usize> {
    if asset_ids.is_empty() {
        return Ok(0);
    }

    let existing_cover: Option<Option<String>> = conn
        .query_row(
            "SELECT cover_asset_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current_cover) = existing_cover else {
        return Err(DbError::NotFound(format!("album not found: {album_id}")));
    };

    let mut seen = HashSet::with_capacity(asset_ids.len());
    let unique_ids: Vec<&String> = asset_ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .collect();
    if unique_ids.is_empty() {
        return Ok(0);
    }

    const CHUNK_SIZE: usize = 400;
    let ts = now_ms();
    with_savepoint(conn, "remove_album_assets", || {
        let mut removed = 0usize;
        for chunk in unique_ids.chunks(CHUNK_SIZE) {
            let mut params: Vec<Value> = vec![Value::Text(album_id.to_string())];
            let mut placeholders = Vec::with_capacity(chunk.len());
            for id in chunk {
                let idx = params.len() + 1;
                params.push(Value::Text((*id).clone()));
                placeholders.push(format!("?{idx}"));
            }
            let rbac_clause = rbac_sql::folder_clause("a", scope, &mut params);
            let del_sql = format!(
                "DELETE FROM album_assets
                 WHERE album_id = ?1
                   AND asset_id IN ({})
                   AND EXISTS (SELECT 1 FROM assets a WHERE a.id = album_assets.asset_id AND {rbac_clause})",
                placeholders.join(", ")
            );
            removed += conn.execute(&del_sql, params_from_iter(params))?;
        }

        if removed > 0 {
            let cover_removed = match current_cover.as_deref() {
                Some(c) => conn
                    .query_row(
                        "SELECT 1 FROM album_assets WHERE album_id = ?1 AND asset_id = ?2 LIMIT 1",
                        params![album_id, c],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .is_none(),
                None => false,
            };
            if cover_removed {
                let next_cover: Option<String> = conn
                    .query_row(
                        "SELECT aa.asset_id
                         FROM album_assets aa
                         JOIN assets a ON a.id = aa.asset_id
                         WHERE aa.album_id = ?1
                           AND a.deleted_at_ms IS NULL
                           AND a.is_hidden = 0
                         ORDER BY aa.position ASC, aa.added_at_ms ASC
                         LIMIT 1",
                        params![album_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                conn.execute(
                    "UPDATE albums SET cover_asset_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![next_cover, ts, album_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE albums SET updated_at_ms = ?1 WHERE id = ?2",
                    params![ts, album_id],
                )?;
            }
        }

        Ok(removed)
    })
}

/// Atomically replaces all `album_shares` for `album_id` and returns the resulting share list.
pub fn replace_album_shares(
    conn: &Connection,
    album_id: &str,
    actor_user_id: &str,
    shares: &[(String, AlbumSharePermission)],
) -> DbResult<Vec<AlbumShareView>> {
    let owner_user_id: Option<String> = conn
        .query_row(
            "SELECT owner_user_id FROM albums WHERE id = ?1",
            params![album_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(owner_user_id) = owner_user_id else {
        return Err(DbError::NotFound(format!("album not found: {album_id}")));
    };

    let ts = now_ms();
    with_savepoint(conn, "replace_album_shares", || {
        conn.execute(
            "DELETE FROM album_shares WHERE album_id = ?1",
            params![album_id],
        )?;

        let mut seen = HashSet::with_capacity(shares.len());
        let mut insert_stmt = conn.prepare(
            "INSERT INTO album_shares (
                album_id, shared_with_user_id, permission, shared_by, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut check_user =
            conn.prepare("SELECT 1 FROM users WHERE id = ?1 AND disabled_at_ms IS NULL")?;

        for (target_user_id, permission) in shares {
            if target_user_id == &owner_user_id || !seen.insert(target_user_id.as_str()) {
                continue;
            }
            let active: Option<i64> = check_user
                .query_row(params![target_user_id], |row| row.get(0))
                .optional()?;
            if active.is_none() {
                continue;
            }
            insert_stmt.execute(params![
                album_id,
                target_user_id,
                permission.as_str(),
                actor_user_id,
                ts,
            ])?;
        }

        conn.execute(
            "UPDATE albums SET updated_at_ms = ?1 WHERE id = ?2",
            params![ts, album_id],
        )?;
        Ok(())
    })?;

    list_album_shares(conn, album_id)
}

/// Lists all active (non-disabled) users for the album sharing picker.
pub fn list_shareable_users(conn: &Connection) -> DbResult<Vec<ShareableUser>> {
    let mut stmt = conn.prepare(
        "SELECT id, display_name, avatar_color
         FROM users
         WHERE disabled_at_ms IS NULL
         ORDER BY display_name COLLATE NOCASE ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ShareableUser {
            id: row.get(0)?,
            display_name: row.get(1)?,
            avatar_color: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Settings of an album's read-only link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumLinkRow {
    pub token: String,
    pub expires_at_ms: Option<i64>,
    pub allow_download: bool,
}

/// The read-only link of `album_id`, if one exists.
pub fn get_album_public_link(conn: &Connection, album_id: &str) -> DbResult<Option<AlbumLinkRow>> {
    Ok(conn
        .query_row(
            "SELECT token, expires_at_ms, allow_download FROM album_public_links WHERE album_id = ?1",
            params![album_id],
            |row| {
                Ok(AlbumLinkRow {
                    token: row.get(0)?,
                    expires_at_ms: row.get(1)?,
                    allow_download: row.get::<_, i64>(2)? != 0,
                })
            },
        )
        .optional()?)
}

/// Creates the read-only link of `album_id` with `token` unless one exists; returns the link.
pub fn ensure_album_public_link(
    conn: &Connection,
    album_id: &str,
    token: &str,
    created_by: &str,
    now_ms: i64,
) -> DbResult<AlbumLinkRow> {
    conn.execute(
        "INSERT OR IGNORE INTO album_public_links (token, album_id, created_by, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![token, album_id, created_by, now_ms],
    )?;
    get_album_public_link(conn, album_id)?
        .ok_or_else(|| crate::error::DbError::NotFound("Album not found.".to_string()))
}

/// Changes an existing link's expiry and download permission.
pub fn update_album_public_link(
    conn: &Connection,
    album_id: &str,
    expires_at_ms: Option<i64>,
    allow_download: bool,
) -> DbResult<Option<AlbumLinkRow>> {
    conn.execute(
        "UPDATE album_public_links SET expires_at_ms = ?1, allow_download = ?2 WHERE album_id = ?3",
        params![expires_at_ms, i64::from(allow_download), album_id],
    )?;
    get_album_public_link(conn, album_id)
}

/// Stops the read-only link of `album_id`; returns whether one existed.
pub fn delete_album_public_link(conn: &Connection, album_id: &str) -> DbResult<bool> {
    Ok(conn.execute(
        "DELETE FROM album_public_links WHERE album_id = ?1",
        params![album_id],
    )? > 0)
}

/// One photo of a link-shared album: `(asset_id, kind, aspect_ratio, capture_at_ms, duration_ms)`.
pub type PublicAlbumRow = (String, String, Option<f64>, i64, Option<i64>);

/// A shared album as seen through its read-only link.
#[derive(Debug, Clone, PartialEq)]
pub struct PublicAlbum {
    pub album_id: String,
    pub title: String,
    pub description: Option<String>,
    pub allow_download: bool,
    /// Visible photos newest first (trashed and hidden ones excluded).
    pub items: Vec<PublicAlbumRow>,
}

/// SQL condition for a link that is still valid at `?2` (epoch ms).
const LINK_NOT_EXPIRED: &str = "(l.expires_at_ms IS NULL OR l.expires_at_ms > ?2)";

/// The link's creator is still an active administrator or contributor (a disabled, deleted or
/// demoted creator's links stop working).
const LINK_OWNER_ACTIVE: &str = "EXISTS (
    SELECT 1 FROM users u
    WHERE u.id = l.created_by AND u.disabled_at_ms IS NULL AND u.role IN ('admin', 'contributor')
)";

/// Asset `a` is in a folder the link's creator can currently see: a link never shows more than
/// its creator could.
const LINK_OWNER_SEES_ASSET: &str = "EXISTS (
    SELECT 1 FROM users u
    WHERE u.id = l.created_by
      AND (u.role = 'admin'
           OR EXISTS (SELECT 1 FROM user_folder_acls ufa
                      WHERE ufa.user_id = u.id AND ufa.folder_id = a.folder_id))
)";

/// Resolves an unexpired read-only link token to its album and visible photos.
pub fn get_public_album(
    conn: &Connection,
    token: &str,
    now_ms: i64,
) -> DbResult<Option<PublicAlbum>> {
    let album: Option<(String, String, Option<String>, i64, String)> = conn
        .query_row(
            &format!(
                "SELECT al.id, al.title, al.description, l.allow_download, al.sort_order
                 FROM album_public_links l
                 JOIN albums al ON al.id = l.album_id
                 WHERE l.token = ?1 AND {LINK_NOT_EXPIRED} AND {LINK_OWNER_ACTIVE}"
            ),
            params![token, now_ms],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((album_id, title, description, allow_download, sort_order)) = album else {
        return Ok(None);
    };
    // The same order the album's owner sees.
    let order_by = match sort_order.as_str() {
        "capture_asc" => "COALESCE(o.capture_at_ms, a.capture_at_ms) ASC, a.id ASC",
        "added_desc" => "aa.added_at_ms DESC, a.id DESC",
        "custom" => "aa.position ASC, aa.added_at_ms ASC, a.id ASC",
        _ => "COALESCE(o.capture_at_ms, a.capture_at_ms) DESC, a.id DESC",
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT a.id, a.kind, a.aspect_ratio,
                COALESCE(o.capture_at_ms, a.capture_at_ms), a.duration_ms
         FROM album_assets aa
         JOIN assets a ON a.id = aa.asset_id
         JOIN album_public_links l ON l.album_id = aa.album_id
         LEFT JOIN user_overrides o ON o.asset_id = a.id
         WHERE aa.album_id = ?1
           AND a.deleted_at_ms IS NULL
           AND a.is_hidden = 0
           AND {LINK_OWNER_SEES_ASSET}
         ORDER BY {order_by}"
    ))?;
    let items = stmt
        .query_map(params![album_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(PublicAlbum {
        album_id,
        title,
        description,
        allow_download: allow_download != 0,
        items,
    }))
}

/// If `asset_id` is a visible photo of the unexpired link `token`, returns
/// `Some((allow_download, kind))`.
pub fn public_album_item(
    conn: &Connection,
    token: &str,
    asset_id: &str,
    now_ms: i64,
) -> DbResult<Option<(bool, String)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT l.allow_download, a.kind
                 FROM album_public_links l
                 JOIN album_assets aa ON aa.album_id = l.album_id
                 JOIN assets a ON a.id = aa.asset_id
                 WHERE l.token = ?1 AND {LINK_NOT_EXPIRED} AND aa.asset_id = ?3
                   AND a.deleted_at_ms IS NULL AND a.is_hidden = 0
                   AND {LINK_OWNER_ACTIVE} AND {LINK_OWNER_SEES_ASSET}"
            ),
            params![token, now_ms, asset_id],
            |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, String>(1)?)),
        )
        .optional()?)
}
