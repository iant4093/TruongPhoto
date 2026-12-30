//! One asset has one folder. Moving just one member of a pair across
//! watched roots must not change the root used to open the other file.
use super::{assets, ingest, map, with_savepoint};
use crate::error::{DbError, DbResult};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use truongphoto_core::{AssetFileView, FileRole};

/// A partner found at the destination with the original bytes, after
/// checking that its old path was vacated. Revalidate its row at commit.
pub struct PartnerMove {
    pub file: AssetFileView,
    pub path: String,
    pub mtime_ms: i64,
}

pub struct MoveResult {
    pub asset_id: String,
    pub refresh: HashMap<String, Vec<String>>,
}

fn stack_key(path: &str) -> String {
    let path = Path::new(path);
    ingest::stem_stack_key(
        path.parent().and_then(|p| p.to_str()).unwrap_or_default(),
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    )
}

/// Keep the stable photo ID, human edits and face decisions on the still.
/// A RAW or movie in a separate folder requires its own preview and probe.
/// Preserve both physical file records, including their original Trash
/// status and evidence used to decide whether a file may be removed.
fn separate_pair(
    conn: &Connection,
    still: &AssetFileView,
    extra: &AssetFileView,
    now_ms: i64,
) -> DbResult<String> {
    let original = &still.asset_id;
    let new_id = uuid::Uuid::new_v4().to_string();
    let is_video = extra.file_role == FileRole::LiveVideo;
    conn.execute(
        "INSERT INTO assets(id,folder_id,kind,primary_file_id,stack_key,
             capture_at_ms,duration_ms,is_hidden,deleted_at_ms,deleted_by,created_at_ms,updated_at_ms)
         SELECT ?1,?2,CASE WHEN ?3 THEN 'video' ELSE 'photo' END,?4,?5,
             COALESCE(v.taken_at_ms,?6),CASE WHEN ?3 THEN a.duration_ms END,
             a.is_hidden,a.deleted_at_ms,a.deleted_by,?7,?7
         FROM assets a LEFT JOIN deterministic_video_meta v ON v.asset_id=a.id AND ?3
         WHERE a.id=?8",
        params![new_id,extra.folder_id,is_video,extra.id,stack_key(&extra.rel_path),extra.mtime_ms,now_ms,original],
    )?;
    conn.execute(
        "UPDATE asset_files SET asset_id=?1,file_role='primary',rescan_required=1 WHERE id=?2",
        params![new_id, extra.id],
    )?;
    if is_video {
        conn.execute(
            "UPDATE deterministic_video_meta SET asset_id=?1 WHERE asset_id=?2",
            params![new_id, original],
        )?;
    }
    conn.execute(
        "UPDATE asset_files SET file_role='primary',
           rescan_required=CASE WHEN EXISTS(SELECT 1 FROM assets WHERE id=?2 AND deleted_at_ms IS NOT NULL)
             THEN 1 ELSE rescan_required END
         WHERE id=?1",
        params![still.id,original],
    )?;
    // Older cached files remain accounted for and evictable. No new
    // viewer or conversion can see the old movie or RAW cache paths.
    conn.execute(
        "UPDATE assets SET folder_id=?1, kind='photo',primary_file_id=?2,
            stack_key=?3,duration_ms=NULL,media_revision=media_revision+1,updated_at_ms=?4
         WHERE id=?5",
        params![
            still.folder_id,
            still.id,
            stack_key(&still.rel_path),
            now_ms,
            original
        ],
    )?;
    map::sync_asset_geo(conn, original)?;
    map::sync_asset_geo(conn, &new_id)?;
    Ok(new_id)
}

fn split_members(files: &[AssetFileView]) -> Option<(&AssetFileView, &AssetFileView)> {
    let [a, b] = files else {
        return None;
    };
    if a.folder_id == b.folder_id {
        return None;
    }
    use FileRole::*;
    match (a.file_role, b.file_role) {
        (JpegCompanion, Raw) | (Primary, LiveVideo) => Some((a, b)),
        (Raw, JpegCompanion) | (LiveVideo, Primary) => Some((b, a)),
        _ => None,
    }
}

/// Version 24. Use only recorded folder IDs. No filesystem access, even if
/// an external volume has been unplugged for the upgrade.
pub(crate) fn repair_folder_links(conn: &Connection, now_ms: i64) -> DbResult<()> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT af.asset_id FROM asset_files af
        JOIN assets a ON a.id=af.asset_id WHERE af.folder_id<>a.folder_id",
    )?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for id in ids {
        let files = assets::load_asset_files(conn, &id)?;
        if let Some((still, extra)) = split_members(&files) {
            separate_pair(conn, still, extra, now_ms)?;
        } else if let Some(file) = files
            .first()
            .filter(|f| files.iter().all(|other| other.folder_id == f.folder_id))
        {
            conn.execute(
                "UPDATE assets SET folder_id=?1,stack_key=?2,media_revision=media_revision+1,
                 updated_at_ms=?3 WHERE id=?4",
                params![file.folder_id, stack_key(&file.rel_path), now_ms, id],
            )?;
            map::sync_asset_geo(conn, &id)?;
        }
    }
    Ok(())
}

pub fn pending_refreshes(conn: &Connection) -> DbResult<HashMap<String, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT af.folder_id,af.rel_path FROM asset_files af JOIN assets a ON a.id=af.asset_id
         JOIN folders f ON f.id=af.folder_id
         WHERE af.rescan_required=1 AND af.is_missing=0 AND a.deleted_at_ms IS NULL
           AND a.purge_claim=0 AND a.is_hidden=0 AND f.is_offline=0",
    )?;
    let mut rows = stmt.query([])?;
    let mut result = HashMap::<String, Vec<String>>::new();
    while let Some(row) = rows.next()? {
        result.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    Ok(result)
}

pub fn move_file(
    conn: &Connection,
    file_id: &str,
    folder: &str,
    path: &str,
    mtime_ms: i64,
    now_ms: i64,
    partner: Option<&PartnerMove>,
) -> DbResult<MoveResult> {
    with_savepoint(conn, "relink_moved_file", || {
        let (id,old_folder):(String,String)=conn.query_row(
            "SELECT af.asset_id,af.folder_id FROM asset_files af JOIN assets a ON af.asset_id=a.id
             WHERE af.id=?1 AND af.is_missing=1 AND a.deleted_at_ms IS NULL
             AND a.purge_claim=0 AND a.is_hidden=0",[file_id],|r|Ok((r.get(0)?,r.get(1)?)))
            .optional()?.ok_or_else(|| DbError::NotFound("File no longer pending a move".into()))?;
        conn.execute(
            "UPDATE asset_files SET folder_id=?1,rel_path=?2,mtime_ms=?3,is_missing=0,updated_at_ms=?4 WHERE id=?5",
            params![folder,path,mtime_ms,now_ms,file_id],
        )?;
        if let Some(moved) = partner
            .filter(|m| m.file.asset_id == id && m.file.id != file_id && old_folder != folder)
        {
            let f = &moved.file;
            let size = i64::try_from(f.file_size)
                .map_err(|_| DbError::Transaction("File size out of range during move".into()))?;
            conn.execute(
                "UPDATE asset_files SET folder_id=?1,rel_path=?2,mtime_ms=?3,is_missing=0,updated_at_ms=?4
                 WHERE id=?5 AND asset_id=?6 AND folder_id=?7 AND rel_path=?8
                   AND file_size=?9 AND partial_blake3=?10 AND content_blake3 IS ?11
                   AND rescan_required=0 AND NOT EXISTS (
                       SELECT 1 FROM asset_files dst WHERE dst.folder_id=?1 AND dst.rel_path=?2
                   )",
                params![folder,moved.path,moved.mtime_ms,now_ms,f.id,id,old_folder,f.rel_path,size,f.partial_blake3,f.content_blake3],
            )?;
        }
        let files = assets::load_asset_files(conn, &id)?;
        let mut refresh = HashMap::<String, Vec<String>>::new();
        let asset_id = if let Some((still, extra)) = split_members(&files) {
            let other = separate_pair(conn, still, extra, now_ms)?;
            if !extra.is_missing {
                refresh
                    .entry(extra.folder_id.clone())
                    .or_default()
                    .push(extra.rel_path.clone());
            }
            if extra.id == file_id {
                other
            } else {
                id
            }
        } else {
            if files.iter().any(|f| f.folder_id != folder) {
                return Err(DbError::Transaction(
                    "Cannot move part of this media group.".into(),
                ));
            }
            let key = files
                .iter()
                .find(|f| matches!(f.file_role, FileRole::Primary | FileRole::Raw))
                .map_or_else(|| stack_key(path), |f| stack_key(&f.rel_path));
            conn.execute(
                "UPDATE assets SET folder_id=?1,stack_key=?2,updated_at_ms=?3 WHERE id=?4",
                params![folder, key, now_ms, id],
            )?;
            if old_folder != folder {
                map::sync_asset_geo(conn, &id)?;
            }
            for f in files
                .iter()
                .filter(|file| file.rescan_required && !file.is_missing)
            {
                refresh
                    .entry(f.folder_id.clone())
                    .or_default()
                    .push(f.rel_path.clone());
            }
            id
        };
        Ok(MoveResult { asset_id, refresh })
    })
}
