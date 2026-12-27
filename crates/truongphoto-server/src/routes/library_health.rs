//! On-demand consistency checks for an active, online library. No inference or
//! writes on GET. A repair always rescans, then rechecks the affected asset
//! versions on the writer. Do not delete a person, a box or an original file.
use crate::{
    error::AppError, extractors::RequireAdmin, ingest::cache_mgr::safe_join_relative,
    state::AppState,
};
use axum::{extract::State, Json};
use serde::Serialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use truongphoto_core::AiTier;
use truongphoto_db::{
    repo,
    rusqlite::{params, Connection},
    DbResult,
};

#[derive(Default, Serialize)]
pub struct Report {
    assets: u64,
    missing_vision_vectors: u64,
    missing_face_vectors: u64,
    missing_thumbnails: u64,
    unreadable_thumbnails: u64,
    pending_thumbnails: u64,
    empty_people: i64,
    incomplete: u64,
    failed: u64,
    pending_writes: i64,
    affected_assets: usize,
    queued: usize,
    reset_thumbnails: usize,
}
#[derive(Default)]
struct Issue {
    updated: i64,
    mask: i64,
    thumbnail: Option<Option<String>>,
}
#[derive(Default)]
struct Scan {
    report: Report,
    issues: HashMap<String, Issue>,
}
impl Scan {
    fn entry(&mut self, id: String, updated: i64) -> &mut Issue {
        let issue = self.issues.entry(id).or_default();
        // File checks precede the database snapshot. Never carry a thumbnail
        // reset across a concurrent change to the underlying asset.
        if issue.updated != updated {
            *issue = Issue {
                updated,
                ..Issue::default()
            };
        }
        issue
    }
}
const ONLINE: &str = "a.deleted_at_ms IS NULL AND a.is_hidden=0 AND EXISTS(
 SELECT 1 FROM folders d WHERE d.id=a.folder_id AND d.is_offline=0)
 AND EXISTS(SELECT 1 FROM asset_files af WHERE af.asset_id=a.id AND af.is_missing=0)";

struct Thumbnail {
    id: String,
    updated: i64,
    relative: Option<String>,
}

const PAGE: usize = 512;

fn thumbnail_page(db: &Connection, after: &str) -> DbResult<Vec<Thumbnail>> {
    let mut stmt = db.prepare_cached(&format!(
        "SELECT a.id,a.updated_at_ms,a.thumb_rel_path FROM assets a
        WHERE a.id>?1 AND a.thumb_ready=1 AND {ONLINE} ORDER BY a.id LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![after, PAGE as i64], |r| {
        Ok(Thumbnail {
            id: r.get(0)?,
            updated: r.get(1)?,
            relative: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn check_files(root: &Path, rows: Vec<Thumbnail>, scan: &mut Scan) {
    // An unmounted or unreadable cache must not trigger a library-wide rebuild.
    if !root.is_dir() {
        scan.report.unreadable_thumbnails += rows.len() as u64;
        return;
    }
    for row in rows {
        if let Some(path) = row
            .relative
            .as_deref()
            .and_then(|s| safe_join_relative(root, s))
        {
            match path.metadata() {
                Ok(meta) if meta.is_file() && meta.len() > 0 => continue,
                Ok(meta) if meta.is_file() => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                _ => {
                    scan.report.unreadable_thumbnails += 1;
                    continue;
                }
            }
        }
        scan.report.missing_thumbnails += 1;
        scan.entry(row.id, row.updated).thumbnail = Some(row.relative);
    }
}

// Return the SQLite reader before touching the filesystem. The AI worker
// stays available while we stat what can be hundreds of thousands of files.
async fn check_thumbnails(
    state: &AppState,
    root: &Path,
    guard: &Arc<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<Scan, AppError> {
    let mut scan = Scan::default();
    let mut after = String::new();
    loop {
        let page = state.db.read(move |db| thumbnail_page(db, &after)).await?;
        let Some(last) = page.last() else { break };
        let done = page.len() < PAGE;
        after = last.id.clone();
        let dir = root.to_owned();
        let running = Arc::clone(guard);
        scan = tokio::task::spawn_blocking(move || {
            let _running = running;
            check_files(&dir, page, &mut scan);
            scan
        })
        .await
        .map_err(|e| AppError::internal(e.to_string()))?;
        if done {
            break;
        }
    }
    Ok(scan)
}

fn inspect(
    conn: &Connection,
    state: &AppState,
    tier: AiTier,
    mut scan: Scan,
    vision: Option<&truongphoto_ai::VectorCoverage>,
) -> DbResult<Scan> {
    // Journal payloads are durable too. Don't queue another analysis while
    // a valid record is waiting to be copied into a flat file.
    let mut stmt=conn.prepare(&format!("SELECT a.id,a.updated_at_ms,v.vector_id FROM vision_embeddings v
       JOIN assets a ON a.id=v.asset_id WHERE v.model_tier=?1 AND {ONLINE}
       AND NOT EXISTS(SELECT 1 FROM vector_log l WHERE l.namespace=?1 AND l.slot=v.vector_id AND l.payload IS NOT NULL)"))?;
    let mut rows = stmt.query([tier.as_str()])?;
    while let Some(r) = rows.next()? {
        let slot = r.get(2)?;
        if !vision
            .map(|idx| idx.has_embedding(slot))
            .transpose()?
            .unwrap_or(false)
        {
            scan.report.missing_vision_vectors += 1;
            scan.entry(r.get(0)?, r.get(1)?).mask |= 1;
        }
    }
    let mut stmt=conn.prepare(&format!("SELECT a.id,a.updated_at_ms,f.vector_id,e.vector_id FROM faces f
        JOIN assets a ON a.id=f.asset_id LEFT JOIN face_embeddings e ON e.face_id=f.id WHERE {ONLINE}
        AND NOT EXISTS(SELECT 1 FROM vector_log l WHERE l.namespace='faces' AND l.slot=f.vector_id AND l.payload IS NOT NULL)"))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let slot = r.get::<_, Option<u32>>(2)?;
        if slot != r.get(3)? || !slot.is_some_and(|n| state.ai.faces_index().has_embedding(n)) {
            scan.report.missing_face_vectors += 1;
            scan.entry(r.get(0)?, r.get(1)?).mask |= 2;
        }
    }
    scan.report.empty_people = conn.query_row(
        "SELECT COUNT(*) FROM people p WHERE
      NOT EXISTS(SELECT 1 FROM faces f WHERE f.person_id=p.id)
      AND NOT EXISTS(SELECT 1 FROM previous_face_choices c WHERE c.person_id=p.id)",
        [],
        |r| r.get(0),
    )?;
    scan.report.pending_writes =
        conn.query_row("SELECT COUNT(*) FROM vector_log", [], |r| r.get(0))?;
    let mut stmt = conn.prepare(&format!(
        "SELECT a.id,a.updated_at_ms,a.thumb_ready,a.ai_stage,
       coalesce(s.refresh,0),coalesce(s.vision=-1,0)+2*coalesce(s.faces=-1,0)+4*coalesce(s.ocr=-1,0)
       FROM assets a LEFT JOIN analysis_status s ON s.asset_id=a.id WHERE {ONLINE}"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        scan.report.assets += 1;
        let failed = r.get::<_, i64>(5)?;
        if r.get::<_, i64>(3)? < 2 || r.get::<_, i64>(4)? != 0 || failed != 0 {
            scan.report.incomplete += 1;
        }
        if failed != 0 {
            scan.report.failed += 1;
            scan.entry(r.get(0)?, r.get(1)?).mask |= failed;
        }
        if !r.get::<_, bool>(2)? {
            scan.report.pending_thumbnails += 1;
        }
    }
    scan.report.affected_assets = scan.issues.len();
    Ok(scan)
}

fn queue(db: &mut Connection, mut scan: Scan, tier: AiTier) -> DbResult<(Report, Vec<String>)> {
    let tx = db.transaction()?;
    if repo::ai::get_ai_index_state(&tx)?.active_vision_tier != tier {
        return Err(truongphoto_db::DbError::InvalidArgument(
            "The vision tier changed. Run the check again.".into(),
        ));
    }
    let analysis = format!(
        "UPDATE assets AS a SET ai_stage=MIN(1,ai_stage)
         WHERE a.id=?1 AND a.updated_at_ms=?2 AND {ONLINE}"
    );
    let thumbnail = format!(
        "UPDATE assets AS a SET thumb_ready=0,thumb_rel_path=NULL
         WHERE a.id=?1 AND a.updated_at_ms=?2 AND a.thumb_ready=1 AND a.thumb_rel_path IS ?3 AND {ONLINE}"
    );
    let mut queued = Vec::new();
    for (id, issue) in scan.issues {
        if issue.mask != 0
            && tx
                .prepare_cached(&analysis)?
                .execute(params![id, issue.updated])?
                != 0
        {
            tx.execute("DELETE FROM ai_skipped_assets WHERE asset_id=?1", [&id])?;
            tx.execute(
                "INSERT INTO analysis_status(asset_id,refresh) VALUES(?1,?2)
                ON CONFLICT(asset_id) DO UPDATE SET refresh=refresh|excluded.refresh",
                params![id, issue.mask],
            )?;
            queued.push(id.clone());
        }
        if let Some(rel) = issue.thumbnail {
            scan.report.reset_thumbnails +=
                tx.prepare_cached(&thumbnail)?
                    .execute(params![id, issue.updated, rel])?;
        }
    }
    scan.report.queued = queued.len();
    tx.commit()?;
    Ok((scan.report, queued))
}

async fn run(state: Arc<AppState>, repair: bool) -> Result<Json<Report>, AppError> {
    let guard = Arc::new(
        state
            .resources
            .health_lock
            .clone()
            .try_lock_owned()
            .map_err(|_| AppError::conflict("A library check is already running."))?,
    );
    let paths = state.default_paths.clone();
    let (tier, thumbs) = state
        .db
        .read(move |db| {
            Ok((
                repo::ai::get_ai_index_state(db)?.active_vision_tier,
                PathBuf::from(repo::settings::load_app_settings(db, &paths)?.thumbnails_dir),
            ))
        })
        .await?;
    let scan = check_thumbnails(&state, &thumbs, &guard).await?;
    let worker = if repair {
        Some(state.ai.worker_lock.clone().lock_owned().await)
    } else {
        None
    };
    let ai = state.ai.clone();
    let (index, guards) = tokio::task::spawn_blocking(move || {
        let index = truongphoto_ai::VectorCoverage::open(
            ai.vectors_dir(),
            &format!("vision_{}", tier.as_str()),
            tier.dim(),
        );
        (index, (guard, worker))
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?;
    let index = index.map_err(|e| AppError::internal(e.to_string()))?;
    let owner = state.clone();
    let (scan, guards) = state
        .db
        .read(move |db| {
            let tx = db.unchecked_transaction()?;
            let scan = inspect(&tx, &owner, tier, scan, index.as_ref())?;
            Ok((scan, guards))
        })
        .await?;
    if !repair {
        return Ok(Json(scan.report));
    }
    let paths = state.default_paths.clone();
    let ai = state.ai.clone();
    let report = state
        .db
        .write(move |db| {
            // A disconnected client must not unlock the worker in the middle of a commit.
            let _guards = guards;
            if Path::new(&repo::settings::load_app_settings(db, &paths)?.thumbnails_dir) != thumbs {
                return Err(truongphoto_db::DbError::InvalidArgument(
                    "The thumbnail directory changed. Run the check again.".into(),
                ));
            }
            let (report, queued) = queue(db, scan, tier)?;
            for id in queued {
                ai.clear_decode_failure(&id);
            }
            if report.queued > 0 {
                ai.notify_work();
            }
            Ok(report)
        })
        .await?;
    *state.resources.dashboard.lock().await = None;
    Ok(Json(report))
}
pub async fn check(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Report>, AppError> {
    run(state, false).await
}
pub async fn repair(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Report>, AppError> {
    run(state, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumbnail(name: &str) -> Thumbnail {
        Thumbnail {
            id: name.to_string(),
            updated: 1,
            relative: Some(name.to_string()),
        }
    }

    #[test]
    fn unavailable_storage_is_not_a_request_to_rebuild_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut scan = Scan::default();
        check_files(&root.join("offline"), vec![thumbnail("offline")], &mut scan);
        std::fs::create_dir(root.join("directory")).unwrap();
        std::fs::write(root.join("empty"), []).unwrap();
        std::fs::write(root.join("good"), [1]).unwrap();
        let rows = ["directory", "empty", "good", "missing"]
            .map(thumbnail)
            .into();
        check_files(root, rows, &mut scan);
        assert_eq!(scan.report.unreadable_thumbnails, 2);
        assert_eq!(scan.report.missing_thumbnails, 2);
        assert_eq!(scan.issues.len(), 2);
        assert!(scan.issues.contains_key("empty"));
        assert!(scan.issues.contains_key("missing"));
        assert!(scan.entry("empty".into(), 2).thumbnail.is_none());
    }

    #[test]
    fn repair_rechecks_visibility_source_and_revision_before_any_write() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        truongphoto_db::migrations::run_migrations(&mut db)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,is_offline,created_at_ms,updated_at_ms)
             VALUES('f','Test','/test',0,1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms,
                                ai_stage,thumb_ready,thumb_rel_path)
             VALUES('a','f','photo',1,1,1,2,1,'a.webp');
             INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
                 file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
             VALUES('file','a','f','a.jpg','primary','image/jpeg','jpg',1,1,'abc',1,1);",
        )?;
        let tier = repo::ai::get_ai_index_state(&db)?.active_vision_tier;
        let make_scan = || {
            let mut scan = Scan::default();
            let issue = scan.entry("a".into(), 1);
            issue.mask = 2;
            issue.thumbnail = Some(Some("a.webp".into()));
            scan
        };
        assert_eq!(thumbnail_page(&db, "")?.len(), 1);
        assert!(thumbnail_page(&db, "a")?.is_empty());
        for change in [
            "UPDATE folders SET is_offline=1",
            "UPDATE asset_files SET is_missing=1",
            "UPDATE assets SET is_hidden=1",
            "UPDATE assets SET updated_at_ms=2",
        ] {
            db.execute_batch(change)?;
            let (report, ids) = queue(&mut db, make_scan(), tier)?;
            assert!(ids.is_empty());
            assert_eq!((report.queued, report.reset_thumbnails), (0, 0));
            db.execute_batch(
                "UPDATE folders SET is_offline=0;
                 UPDATE asset_files SET is_missing=0;
                 UPDATE assets SET is_hidden=0,updated_at_ms=1;",
            )?;
        }
        let (report, ids) = queue(&mut db, make_scan(), tier)?;
        assert_eq!((report.queued, report.reset_thumbnails), (1, 1));
        assert_eq!(ids, ["a"]);
        Ok(())
    }
}
