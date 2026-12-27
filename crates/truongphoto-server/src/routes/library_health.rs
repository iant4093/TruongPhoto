//! On-demand consistency checks for an active, online library. No inference or
//! writes on GET. A repair always rescans, then rechecks the affected asset
//! versions on the writer. Do not delete a person, a box or an original file.
use crate::{
    error::AppError, extractors::RequireAdmin, ingest::cache_mgr::safe_join_relative,
    state::AppState,
};
use axum::{extract::State, Json};
use serde::Serialize;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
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
        self.issues.entry(id).or_insert_with(|| Issue {
            updated,
            ..Issue::default()
        })
    }
}
const ONLINE: &str = "a.deleted_at_ms IS NULL AND a.is_hidden=0 AND EXISTS(
 SELECT 1 FROM folders d WHERE d.id=a.folder_id AND d.is_offline=0)
 AND EXISTS(SELECT 1 FROM asset_files af WHERE af.asset_id=a.id AND af.is_missing=0)";

fn inspect(
    conn: &Connection,
    state: &AppState,
    tier: AiTier,
    thumbs: PathBuf,
    vision: Option<&truongphoto_ai::VectorCoverage>,
) -> DbResult<Scan> {
    let mut scan = Scan::default();
    // Journal payloads are durable too. Don't queue another analysis while
    // a valid record is waiting to be copied into a flat file.
    let mut stmt=conn.prepare(&format!("SELECT a.id,a.updated_at_ms,v.vector_id FROM vision_embeddings v
       JOIN assets a ON a.id=v.asset_id WHERE v.model_tier=?1 AND {ONLINE}
       AND NOT EXISTS(SELECT 1 FROM vector_log l WHERE l.namespace=?1 AND l.slot=v.vector_id AND l.payload IS NOT NULL)"))?;
    let mut rows = stmt.query([tier.as_str()])?;
    while let Some(r) = rows.next()? {
        let slot = r.get(2)?;
        if !vision.is_some_and(|idx| idx.has_embedding(slot)) {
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
        "SELECT a.id,a.updated_at_ms,a.thumb_ready,a.thumb_rel_path,a.ai_stage,
       coalesce(s.refresh,0),coalesce(s.vision=-1,0)+2*coalesce(s.faces=-1,0)+4*coalesce(s.ocr=-1,0)
       FROM assets a LEFT JOIN analysis_status s ON s.asset_id=a.id WHERE {ONLINE}"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        scan.report.assets += 1;
        let failed = r.get::<_, i64>(6)?;
        if r.get::<_, i64>(4)? < 2 || r.get::<_, i64>(5)? != 0 || failed != 0 {
            scan.report.incomplete += 1;
        }
        if failed != 0 {
            scan.report.failed += 1;
            scan.entry(r.get(0)?, r.get(1)?).mask |= failed;
        }
        if !r.get::<_, bool>(2)? {
            scan.report.pending_thumbnails += 1;
            continue;
        }
        let rel = r.get::<_, Option<String>>(3)?;
        if !rel
            .as_deref()
            .and_then(|s| safe_join_relative(&thumbs, s))
            .and_then(|p| p.metadata().ok())
            .is_some_and(|m| m.is_file() && m.len() > 0)
        {
            scan.report.missing_thumbnails += 1;
            scan.entry(r.get(0)?, r.get(1)?).thumbnail = Some(rel);
        }
    }
    scan.report.affected_assets = scan.issues.len();
    Ok(scan)
}

fn queue(db: &mut Connection, mut scan: Scan, tier: AiTier) -> DbResult<Report> {
    let tx = db.transaction()?;
    if repo::ai::get_ai_index_state(&tx)?.active_vision_tier != tier {
        return Err(truongphoto_db::DbError::InvalidArgument(
            "The vision tier changed. Run the check again.".into(),
        ));
    }
    for (id, issue) in scan.issues {
        if issue.mask != 0
            && tx.execute(
                "UPDATE assets SET ai_stage=MIN(1,ai_stage)
            WHERE id=?1 AND updated_at_ms=?2 AND deleted_at_ms IS NULL AND is_hidden=0",
                params![id, issue.updated],
            )? != 0
        {
            tx.execute("DELETE FROM ai_skipped_assets WHERE asset_id=?1", [&id])?;
            tx.execute(
                "INSERT INTO analysis_status(asset_id,refresh) VALUES(?1,?2)
                ON CONFLICT(asset_id) DO UPDATE SET refresh=refresh|excluded.refresh",
                params![id, issue.mask],
            )?;
            scan.report.queued += 1;
        }
        if let Some(rel) = issue.thumbnail {
            scan.report.reset_thumbnails+=tx.execute("UPDATE assets SET thumb_ready=0,thumb_rel_path=NULL
                WHERE id=?1 AND updated_at_ms=?2 AND thumb_ready=1 AND thumb_rel_path IS ?3 AND deleted_at_ms IS NULL",
                params![id,issue.updated,rel])?;
        }
    }
    tx.commit()?;
    Ok(scan.report)
}

async fn run(state: Arc<AppState>, repair: bool) -> Result<Json<Report>, AppError> {
    let _scan = state
        .resources
        .health_lock
        .try_lock()
        .map_err(|_| AppError::conflict("A library check is already running."))?;
    let _worker = if repair {
        Some(state.ai.worker_lock.lock().await)
    } else {
        None
    };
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
    let ai = state.ai.clone();
    let index = tokio::task::spawn_blocking(move || {
        truongphoto_ai::VectorCoverage::open(
            ai.vectors_dir(),
            &format!("vision_{}", tier.as_str()),
            tier.dim(),
        )
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?
    .map_err(|e| AppError::internal(e.to_string()))?;
    let owner = state.clone();
    let scan = state
        .db
        .read(move |db| {
            let tx = db.unchecked_transaction()?;
            inspect(&tx, &owner, tier, thumbs, index.as_ref())
        })
        .await?;
    if !repair {
        return Ok(Json(scan.report));
    }
    let ids = scan.issues.keys().cloned().collect::<Vec<_>>();
    let report = state.db.write(move |db| queue(db, scan, tier)).await?;
    for id in ids {
        state.ai.clear_decode_failure(&id);
    }
    *state.resources.dashboard.lock().await = None;
    state.ai.notify_work();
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
