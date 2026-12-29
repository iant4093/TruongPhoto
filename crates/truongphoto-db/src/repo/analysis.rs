//! Engine completion includes successful empty detections. Keep prior results
//! searchable while a requested refresh is waiting or a model is unavailable.
use crate::{
    rusqlite::{params, Connection},
    DbResult,
};
use truongphoto_core::{AiTier, OcrQuality};

#[derive(Clone, Copy, Debug, Default)]
pub struct Engines {
    pub vision: bool,
    pub faces: bool,
    pub ocr: bool,
}
impl Engines {
    pub fn any(self) -> bool {
        self.vision || self.faces || self.ocr
    }
    pub fn mask(self) -> i64 {
        i64::from(self.vision) + 2 * i64::from(self.faces) + 4 * i64::from(self.ocr)
    }
}

pub fn request_refresh(db: &Connection, now: i64) -> DbResult<u64> {
    super::with_savepoint(db, "refresh_engines", || {
        db.execute("DELETE FROM ai_skipped_assets WHERE asset_id IN (SELECT id FROM assets WHERE deleted_at_ms IS NULL)",[])?;
        db.execute("INSERT INTO analysis_status(asset_id,refresh) SELECT id,7 FROM assets WHERE deleted_at_ms IS NULL
            ON CONFLICT(asset_id) DO UPDATE SET refresh=7",[])?;
        super::ai::reset_all_assets_ai_stage_to_1(db, now)
    })
}

/// Newly available engines need only the photos still missing that result.
/// Successful empty detections count as complete. A model change alone must
/// not undo a permanent decode skip or re-run independent engines.
#[derive(Clone, Copy)]
pub enum OptionalEngine {
    Faces,
    Text(OcrQuality),
}

pub fn requeue_missing(db: &Connection, engine: OptionalEngine, now: i64) -> DbResult<u64> {
    let changed = match engine {
        OptionalEngine::Faces => db.execute(
            "UPDATE assets AS a SET ai_stage=1, updated_at_ms=?1
             WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0 AND a.ai_stage>1
               AND NOT EXISTS(SELECT 1 FROM ai_skipped_assets WHERE asset_id=a.id)
               AND (EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=a.id AND (refresh & 2)!=0)
                  OR (NOT EXISTS(SELECT 1 FROM faces WHERE asset_id=a.id)
                  AND NOT EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=a.id AND faces=1)))",
            [now],
        )?,
        OptionalEngine::Text(quality) => db.execute(
            "UPDATE assets AS a SET ai_stage=1, updated_at_ms=?1
             WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0 AND a.ai_stage>1
               AND NOT EXISTS(SELECT 1 FROM ai_skipped_assets WHERE asset_id=a.id)
               AND (EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=a.id AND (refresh & 4)!=0)
                  OR (NOT EXISTS(SELECT 1 FROM ocr_documents WHERE asset_id=a.id AND model_id=?2)
                  AND NOT EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=a.id AND ocr=1 AND ocr_model=?2)))",
            params![now,quality.document_model_id()],
        )?,
    };
    Ok(changed as u64)
}

pub fn needed(
    db: &Connection,
    id: &str,
    tier: AiTier,
    quality: OcrQuality,
    available: Engines,
) -> DbResult<Engines> {
    let mut query = db.prepare_cached("SELECT COALESCE((SELECT refresh FROM analysis_status WHERE asset_id=?1),0),
        EXISTS(SELECT 1 FROM vision_embeddings WHERE model_tier=?2 AND asset_id=?1),
        EXISTS(SELECT 1 FROM faces WHERE asset_id=?1) OR EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=?1 AND faces=1),
        EXISTS(SELECT 1 FROM ocr_documents WHERE asset_id=?1 AND model_id=?3) OR
        EXISTS(SELECT 1 FROM analysis_status WHERE asset_id=?1 AND ocr=1 AND ocr_model=?3)")?;
    Ok(query.query_row(
        params![id, tier.as_str(), quality.document_model_id()],
        |row| {
            let refresh = row.get::<_, i64>(0)?;
            Ok(Engines {
                vision: available.vision && (refresh & 1 != 0 || !row.get::<_, bool>(1)?),
                faces: available.faces && (refresh & 2 != 0 || !row.get::<_, bool>(2)?),
                ocr: available.ocr && (refresh & 4 != 0 || !row.get::<_, bool>(3)?),
            })
        },
    )?)
}

pub fn record(
    db: &Connection,
    id: &str,
    quality: OcrQuality,
    attempt: Engines,
    ok: Engines,
) -> DbResult<()> {
    let status = |ran: bool, success: bool| {
        if !ran {
            0
        } else if success {
            1
        } else {
            -1
        }
    };
    db.execute(
        "INSERT INTO analysis_status(asset_id,vision,faces,ocr,ocr_model) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(asset_id) DO UPDATE SET
         vision=CASE WHEN excluded.vision=0 THEN vision ELSE excluded.vision END,
         faces=CASE WHEN excluded.faces=0 THEN faces ELSE excluded.faces END,
         ocr=CASE WHEN excluded.ocr=0 THEN ocr ELSE excluded.ocr END,
         ocr_model=CASE WHEN excluded.ocr=0 THEN ocr_model ELSE excluded.ocr_model END,
         refresh=refresh & ~?6",
        params![
            id,
            status(attempt.vision, ok.vision),
            status(attempt.faces, ok.faces),
            status(attempt.ocr, ok.ocr),
            quality.document_model_id(),
            ok.mask() & attempt.mask()
        ],
    )?;
    Ok(())
}

/// The on-disk file and stack revision used by one decode. A saved edit
/// can preserve both the partial fingerprint and its original timestamp.
#[derive(Clone)]
pub struct AnalysisSource {
    file_id: String,
    sample: String,
    content: Option<[u8; 32]>,
    revision: i64,
}

impl AnalysisSource {
    pub fn new(file: &truongphoto_core::models::AssetFileView, revision: i64) -> Self {
        Self {
            file_id: file.id.clone(),
            sample: file.partial_blake3.clone(),
            content: file.content_blake3,
            revision,
        }
    }

    /// Apply the same check to a successful result and to a failure which
    /// would permanently skip the file. Both runs can outlive the photo.
    pub fn still_current(&self, db: &Connection, id: &str) -> DbResult<bool> {
        let mut stmt = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM asset_files af JOIN assets a ON af.asset_id=a.id
              WHERE af.id=?1 AND af.partial_blake3=?2 AND af.content_blake3 IS ?3
                AND af.asset_id=?4 AND af.is_missing=0 AND a.media_revision=?5
                AND a.deleted_at_ms IS NULL AND a.is_hidden=0)",
        )?;
        Ok(stmt.query_row(
            params![self.file_id, self.sample, self.content, id, self.revision],
            |r| r.get(0),
        )?)
    }
}

pub fn progress(db: &Connection, tier: AiTier, quality: OcrQuality) -> DbResult<serde_json::Value> {
    Ok(db.query_row("SELECT COUNT(*),
        COUNT(*) FILTER(WHERE (coalesce(s.refresh,0)&1)=0 AND coalesce(s.vision,0)>=0 AND EXISTS(SELECT 1 FROM vision_embeddings WHERE model_tier=?1 AND asset_id=a.id)),
        COUNT(*) FILTER(WHERE (coalesce(s.refresh,0)&2)=0 AND coalesce(s.faces,0)>=0 AND (s.faces=1 OR EXISTS(SELECT 1 FROM faces WHERE asset_id=a.id))),
        COUNT(*) FILTER(WHERE (coalesce(s.refresh,0)&4)=0 AND coalesce(s.ocr,0)>=0 AND ((s.ocr=1 AND s.ocr_model=?2) OR EXISTS(SELECT 1 FROM ocr_documents WHERE asset_id=a.id AND model_id=?2))),
        COUNT(*) FILTER(WHERE s.vision=-1), COUNT(*) FILTER(WHERE s.faces=-1), COUNT(*) FILTER(WHERE s.ocr=-1),
        (SELECT COUNT(*) FROM vector_log)
        FROM assets a JOIN folders f ON f.id=a.folder_id LEFT JOIN analysis_status s ON a.id=s.asset_id
        WHERE a.deleted_at_ms IS NULL AND a.is_hidden=0 AND f.is_offline=0
        AND EXISTS(SELECT 1 FROM asset_files af WHERE af.asset_id=a.id AND af.is_missing=0)",
        params![tier.as_str(),quality.document_model_id()],|r|{
            let n=|i|r.get::<_,i64>(i);
            Ok(serde_json::json!({"total":n(0)?,"vision":n(1)?,"faces":n(2)?,"ocr":n(3)?,
               "vision_errors":n(4)?,"face_errors":n(5)?,"ocr_errors":n(6)?,"pending_vectors":n(7)?}))
        })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> DbResult<Connection> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','F','/f',1,1);
          INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES('a','f','photo',1,1,1);
          INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
          VALUES('af','a','f','a.jpg','primary','image/jpeg','jpg',100,1,'old',1,1)")?;
        Ok(db)
    }

    #[test]
    fn completed_empty_engine_and_partial_failure_are_distinct() -> DbResult<()> {
        let db = fixture()?;
        let tier = AiTier::Tier1;
        let quality = OcrQuality::Standard;
        let both = Engines {
            faces: true,
            ocr: true,
            vision: false,
        };
        let faces = Engines {
            faces: true,
            ..Default::default()
        };
        assert_eq!(needed(&db, "a", tier, quality, both)?.mask(), 6);
        record(&db, "a", quality, both, faces)?;
        let status = progress(&db, tier, quality)?;
        assert_eq!(status["faces"], 1);
        assert_eq!(status["ocr_errors"], 1);
        let ocr = needed(&db, "a", tier, quality, both)?;
        assert_eq!(ocr.mask(), 4);
        record(&db, "a", quality, ocr, ocr)?;
        assert!(!needed(&db, "a", tier, quality, both)?.any());
        assert_eq!(needed(&db, "a", tier, OcrQuality::Better, both)?.mask(), 4);
        request_refresh(&db, 20)?;
        let status = progress(&db, tier, quality)?;
        assert_eq!(status["faces"], 0);
        assert_eq!(status["ocr"], 0);
        assert_eq!(needed(&db, "a", tier, quality, both)?.mask(), 6);
        record(&db, "a", quality, both, both)?;
        assert!(!needed(&db, "a", tier, quality, both)?.any());
        Ok(())
    }

    #[test]
    fn replaced_file_drops_invalid_faces_and_keeps_newer_journal_writes() -> DbResult<()> {
        let db = fixture()?;
        db.execute_batch("INSERT INTO people(id,name,created_at_ms,updated_at_ms) VALUES('p','Ann',1,1);
          INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,created_at_ms,updated_at_ms)
          VALUES('face','a','p',0,0,1,1,0.9,9,'manual',1,1);
          INSERT INTO face_embeddings VALUES(9,'face',1);
          INSERT INTO vision_embeddings VALUES('tier1',10,'a',0,1);
          INSERT INTO vector_log(namespace,slot,payload) VALUES('faces',9,X'1234');
          UPDATE asset_files SET partial_blake3='new' WHERE id='af'")?;
        let mut source = AnalysisSource {
            file_id: "af".into(),
            sample: "old".into(),
            content: None,
            revision: 0,
        };
        assert!(!source.still_current(&db, "a")?);
        source.sample = "new".into();
        assert!(source.still_current(&db, "a")?);
        db.execute(
            "UPDATE asset_files SET content_blake3=zeroblob(32) WHERE id='af'",
            [],
        )?;
        assert!(!source.still_current(&db, "a")?);
        source.content = Some([0; 32]);
        assert!(source.still_current(&db, "a")?);
        crate::repo::ingest::forget_vision_results(&db, "a", 2)?;
        assert!(!source.still_current(&db, "a")?);
        source.revision += 1;
        assert!(source.still_current(&db, "a")?);
        // A second file save before the worker catches up.
        crate::repo::ingest::forget_vision_results(&db, "a", 3)?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM previous_face_choices WHERE person_id='p' AND slot=9",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            1
        );
        db.execute("DELETE FROM vector_log WHERE seq<=1", [])?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM vector_log WHERE payload IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            2
        );
        for table in ["faces", "face_embeddings", "vision_embeddings"] {
            assert_eq!(
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
        }
        assert_eq!(
            db.query_row("SELECT person_id FROM previous_face_choices", [], |r| {
                r.get::<_, String>(0)
            })?,
            "p"
        );
        assert_eq!(
            db.query_row("SELECT person_id FROM pending_centroids", [], |r| r
                .get::<_, String>(0))?,
            "p"
        );
        Ok(())
    }
}
