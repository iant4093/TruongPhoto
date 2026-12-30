use crate::error::{DbError, DbResult};
use chrono::Utc;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use tracing::info;

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: include_str!("../migrations/0001_initial.sql"),
    },
    Migration {
        version: 2,
        name: "0002_phase1_media",
        sql: include_str!("../migrations/0002_phase1_media.sql"),
    },
    Migration {
        version: 3,
        name: "0003_phase2_ai",
        sql: include_str!("../migrations/0003_phase2_ai.sql"),
    },
    Migration {
        version: 4,
        name: "0004_phase3_chat_map",
        sql: include_str!("../migrations/0004_phase3_chat_map.sql"),
    },
    Migration {
        version: 5,
        name: "0005_r5_perf_indexes",
        sql: include_str!("../migrations/0005_r5_perf_indexes.sql"),
    },
    Migration {
        version: 6,
        name: "0006_universal_stacks",
        sql: include_str!("../migrations/0006_universal_stacks.sql"),
    },
    Migration {
        version: 7,
        name: "0007_face_quality",
        sql: include_str!("../migrations/0007_face_quality.sql"),
    },
    Migration {
        version: 8,
        name: "0008_asset_avg_rgb",
        sql: include_str!("../migrations/0008_asset_avg_rgb.sql"),
    },
    Migration {
        version: 9,
        name: "0009_ai_model_choices",
        sql: include_str!("../migrations/0009_ai_model_choices.sql"),
    },
    Migration {
        version: 10,
        name: "0010_merge_dupes_thumbhash",
        sql: include_str!("../migrations/0010_merge_dupes_thumbhash.sql"),
    },
    Migration {
        version: 11,
        name: "0011_asset_sharpness",
        sql: include_str!("../migrations/0011_asset_sharpness.sql"),
    },
    Migration {
        version: 12,
        name: "0012_album_public_links",
        sql: include_str!("../migrations/0012_album_public_links.sql"),
    },
    Migration {
        version: 13,
        name: "0013_cleanup_smart_albums_links",
        sql: include_str!("../migrations/0013_cleanup_smart_albums_links.sql"),
    },
    Migration {
        version: 14,
        name: "0014_stack_covers",
        sql: include_str!("../migrations/0014_stack_covers.sql"),
    },
    Migration {
        version: 15,
        name: "0015_purge_claim",
        sql: include_str!("../migrations/0015_purge_claim.sql"),
    },
    Migration {
        version: 16,
        name: "0016_ai_skipped_assets",
        sql: include_str!("../migrations/0016_ai_skipped_assets.sql"),
    },
    Migration {
        version: 17,
        name: "0017_drop_asset_histograms",
        sql: include_str!("../migrations/0017_drop_asset_histograms.sql"),
    },
    Migration {
        version: 18,
        name: "0018_vision_embeddings_asset_index",
        sql: include_str!("../migrations/0018_vision_embeddings_asset_index.sql"),
    },
    Migration {
        version: 19,
        name: "0019_runtime_compatibility",
        sql: include_str!("../migrations/0019_runtime_compatibility.sql"),
    },
    Migration {
        version: 20,
        name: "0020_people_review",
        sql: include_str!("../migrations/0020_people_review.sql"),
    },
    Migration {
        version: 21,
        name: "0021_library_facets",
        sql: include_str!("../migrations/0021_library_facets.sql"),
    },
    Migration {
        version: 22,
        name: "0022_scanned_content",
        sql: include_str!("../migrations/0022_scanned_content.sql"),
    },
    Migration {
        version: 23,
        name: "0023_cache_usage",
        sql: include_str!("../migrations/0023_cache_usage.sql"),
    },
    Migration {
        version: 24,
        name: "0024_paired_folders",
        sql: include_str!("../migrations/0024_paired_folders.sql"),
    },
];

/// Creates `schema_migrations` if missing and applies all pending migrations atomically.
///
/// Safe to invoke on every database open (already-applied versions are skipped).
pub fn run_migrations(conn: &mut Connection) -> DbResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version       INTEGER PRIMARY KEY,
            name          TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL
        );",
    )?;
    let applied = tx
        .prepare("SELECT version, name FROM schema_migrations")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<BTreeMap<_, _>, _>>()?;

    // Two early preview migrations occupied the release's 16 and 17 slots.
    // Keep the original map through the transaction so we can both install
    // the missing desktop changes and record the preview features at 20/21.
    let previews = [
        (16, "0016_people_review", 20),
        (17, "0017_library_facets", 21),
    ];
    for (&version, name) in &applied {
        let known = MIGRATIONS
            .iter()
            .any(|m| m.version == version && m.name == name)
            || previews.iter().any(|(v, n, _)| version == *v && name == n);
        if !known {
            return Err(DbError::Migration(format!(
                "This library has an unrecognized schema at version {version}. Open it with the TruongPhoto version that last updated it or a compatible newer release."
            )));
        }
    }

    let mut changes = Vec::new();
    for migration in MIGRATIONS {
        if applied.get(&migration.version).map(String::as_str) == Some(migration.name) {
            continue;
        }
        let in_preview = previews.iter().any(|(old, name, new)| {
            migration.version == *new && applied.get(old).map(String::as_str) == Some(*name)
        });
        if !in_preview {
            tx.execute_batch(migration.sql)?;
            if migration.version == 24 {
                crate::repo::file_moves::repair_folder_links(&tx, Utc::now().timestamp_millis())?;
            }
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(version) DO UPDATE SET name=excluded.name, applied_at_ms=excluded.applied_at_ms",
            params![migration.version, migration.name, Utc::now().timestamp_millis()],
        )?;
        changes.push(migration);
    }
    tx.commit()?;
    for migration in changes {
        info!(
            version = migration.version,
            name = migration.name,
            "applied database migration"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo;
    use std::time::{Duration, Instant};
    use truongphoto_core::RbacScope;

    #[test]
    fn existing_desktop_versions_are_not_mistaken_for_review_migrations() -> DbResult<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        for m in MIGRATIONS.iter().filter(|m| m.version <= 15) {
            db.execute_batch(m.sql)?;
        }
        db.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL,applied_at_ms INTEGER NOT NULL);
        DROP TABLE asset_histograms;
        CREATE TABLE ai_skipped_assets(asset_id TEXT PRIMARY KEY NOT NULL REFERENCES assets(id) ON DELETE CASCADE,skipped_at_ms INTEGER NOT NULL) WITHOUT ROWID;
        INSERT INTO schema_migrations VALUES(16,'0016_ai_skipped_assets',1),(17,'0017_drop_asset_histograms',1),(18,'0018_vision_embeddings_asset_index',1);
        INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','Test','/test',1,1);
        INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES('test','f','photo',1,1,1);
        INSERT INTO ai_skipped_assets VALUES('test',1);")?;
        for m in MIGRATIONS.iter().filter(|m| m.version <= 15) {
            db.execute(
                "INSERT INTO schema_migrations VALUES(?1,?2,1)",
                params![m.version, m.name],
            )?;
        }
        run_migrations(&mut db)?;
        run_migrations(&mut db)?;
        assert_eq!(
            repo::search::quick_chat_summary(&db, &RbacScope::AdminAll)?.total_assets,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM ai_skipped_assets", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        db.prepare(
            "SELECT f.ignored,a.media_revision FROM faces f,assets a,vector_log,people_history",
        )?;
        Ok(())
    }

    fn legacy_schema(last: i64) -> DbResult<Connection> {
        let db = Connection::open_in_memory()?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL,applied_at_ms INTEGER NOT NULL);")?;
        for m in MIGRATIONS.iter().filter(|m| m.version <= last) {
            db.execute_batch(m.sql)?;
            db.execute(
                "INSERT INTO schema_migrations VALUES(?1,?2,1)",
                params![m.version, m.name],
            )?;
        }
        Ok(db)
    }

    #[test]
    fn desktop_21_preserves_file_dates_and_does_not_assume_a_full_comparison() -> DbResult<()> {
        let mut db = legacy_schema(21)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES ('f','Photos','/photos',1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms,thumb_rel_path)
             VALUES ('a','f','photo',1,1,1,'first.webp');
             INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
                                     file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
             VALUES ('x','a','f','first.jpg','primary','image/jpeg','jpg',246812,1234,'legacy',1,1);",
        )?;
        for _ in 0..2 {
            run_migrations(&mut db)?;
            let entry =
                crate::repo::ingest::get_folder_file_by_rel_path(&db, "f", "first.jpg")?.unwrap();
            assert_eq!(entry.mtime_ms, 1234);
            assert!(!entry.rescan_required);
            assert_eq!(entry.content_blake3, None);
            assert_eq!(
                entry.compare(246812, "legacy", Some([0; 32])),
                crate::repo::ingest::ContentMatch::Unverified
            );
            assert_eq!(
                db.query_row("SELECT thumb_rel_path FROM assets WHERE id='a'", [], |r| {
                    r.get::<_, String>(0)
                })?,
                "first.webp"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn desktop_upgrade_and_paired_restore_preserve_people_and_search() -> DbResult<()> {
        use crate::{backup, DbHandle};
        use std::{fs, path::Path};

        fn vector(dim: usize, hot: usize) -> Vec<u8> {
            let mut bytes = vec![0; 32 + dim * 2];
            bytes[..8].copy_from_slice(b"TPVEC16\0");
            bytes[8..12].copy_from_slice(&(dim as u32).to_le_bytes());
            bytes[16..24].copy_from_slice(&1u64.to_le_bytes());
            bytes[32 + hot * 2..34 + hot * 2].copy_from_slice(&0x3c00u16.to_le_bytes());
            bytes
        }

        fn copy_pair(db: &Path, vectors: &Path, destination: &Path) -> DbResult<()> {
            let target = destination.join("vectors");
            fs::create_dir_all(&target)?;
            fs::copy(db, destination.join("library.db"))?;
            for file in ["faces.f16", "vision_tier1.f16"] {
                fs::copy(vectors.join(file), target.join(file))?;
            }
            Ok(())
        }

        fn check(dir: &Path, version: i64) -> DbResult<()> {
            let db = Connection::open_with_flags(
                dir.join("library.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let count = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0));
            assert_eq!(
                count("SELECT MAX(version) FROM schema_migrations")?,
                version
            );
            assert_eq!(count("SELECT COUNT(*) FROM pragma_foreign_key_check")?, 0);
            assert_eq!(
                db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))?,
                "ok"
            );
            let joins = "SELECT COUNT(*) FROM faces f JOIN people p ON p.id=f.person_id
                JOIN face_embeddings e ON e.face_id=f.id AND f.vector_id=e.vector_id
                JOIN vision_embeddings v ON v.asset_id=f.asset_id AND v.model_tier='tier1'
                JOIN person_merge_dismissals m ON m.person_b=p.id
                JOIN people other ON m.person_a=other.id
                WHERE p.is_pinned=1 AND p.cover_face_id=f.id AND f.assigned_by='manual'
                  AND other.is_hidden=1 AND e.vector_id=0 AND v.vector_id=0";
            assert_eq!(count(joins)?, 1);
            assert_eq!(count("SELECT COUNT(*) FROM ai_skipped_assets")?, 1);
            assert_eq!(fs::read(dir.join("vectors/faces.f16"))?, vector(512, 73));
            let image = dir.join("vectors/vision_tier1.f16");
            assert_eq!(fs::read(image)?, vector(768, 99));
            Ok(())
        }

        let root = tempfile::tempdir()?;
        let original = root.path().join("original");
        let files = original.join("vectors");
        fs::create_dir_all(&files)?;
        let path = original.join("library.db");
        let old = legacy_schema(18)?;
        old.execute_batch(
            "INSERT INTO folders(id,name,root_path,is_offline,created_at_ms,updated_at_ms)
             VALUES('online','Sample','/sample',0,1,1),('offline','Unavailable','/off',1,1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
             VALUES('a','online','photo',22,1,1),('b','offline','photo',23,1,1);
             INSERT INTO ai_skipped_assets VALUES('b',1);
             INSERT INTO people(id,name,is_hidden,is_pinned,created_at_ms,updated_at_ms)
             VALUES('pinned','Sample A',0,1,1,1),('hidden','Sample B',1,0,1,1);
             INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,
                 vector_id,assigned_by,created_at_ms,updated_at_ms)
             VALUES('face0','a','pinned',.1,.1,.3,.3,.98,0,'manual',1,1);
             UPDATE people SET cover_face_id='face0' WHERE id='pinned';
             INSERT INTO face_embeddings VALUES(0,'face0',1);
             INSERT INTO vision_embeddings VALUES('tier1',0,'a',0,1);
             INSERT INTO person_merge_dismissals VALUES('hidden','pinned',1);",
        )?;
        old.execute("VACUUM INTO ?1", [path.to_str().unwrap()])?;
        drop(old);
        fs::write(files.join("faces.f16"), vector(512, 73))?;
        fs::write(files.join("vision_tier1.f16"), vector(768, 99))?;
        check(&original, 18)?;

        let working = root.path().join("working");
        copy_pair(&path, &files, &working)?;
        let current = working.join("library.db");
        let latest = MIGRATIONS.last().unwrap().version;
        for _ in 0..2 {
            DbHandle::open(&current)?.shutdown().await?;
            check(&working, latest)?;
        }
        let saved = backup::backup_blocking(
            &current,
            &root.path().join("backups"),
            1,
            Some(&working.join("vectors")),
        )?;
        assert!(backup::companion_size(&saved.path).is_some());
        let restored = root.path().join("restored");
        copy_pair(
            &saved.path,
            &saved.path.with_extension("vectors"),
            &restored,
        )?;
        DbHandle::open(restored.join("library.db"))?
            .shutdown()
            .await?;
        check(&restored, latest)?;
        check(&original, 18)
    }

    #[test]
    fn preview_migrations_keep_choices_and_add_desktop_steps_once() -> DbResult<()> {
        let mut db = legacy_schema(15)?;
        for (version, name, released) in [
            (16, "0016_people_review", 20),
            (17, "0017_library_facets", 21),
        ] {
            db.execute_batch(
                MIGRATIONS
                    .iter()
                    .find(|m| m.version == released)
                    .unwrap()
                    .sql,
            )?;
            db.execute(
                "INSERT INTO schema_migrations VALUES(?1,?2,1)",
                params![version, name],
            )?;
        }
        db.execute("INSERT INTO people_history(label,created_at_ms,scope,before_json,after_json) VALUES('saved',1,'[]','{}','{}')",[])?;
        run_migrations(&mut db)?;
        run_migrations(&mut db)?;
        let names = db
            .prepare("SELECT name FROM schema_migrations ORDER BY version")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(names, MIGRATIONS.iter().map(|m| m.name).collect::<Vec<_>>());
        assert_eq!(
            db.query_row("SELECT label FROM people_history", [], |r| r
                .get::<_, String>(0))?,
            "saved"
        );
        db.prepare("SELECT asset_id FROM ai_skipped_assets")?;
        Ok(())
    }

    #[test]
    fn existing_cache_totals_follow_replacements_rollback_and_asset_cleanup() -> DbResult<()> {
        let mut db = legacy_schema(22)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms)
             VALUES('home','Test','/photos',1,1);
             INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms)
             VALUES('photo','home','photo',100,1,1);
             INSERT INTO lru_cache_entries VALUES
                ('original','photo','raw_full','raw/photo',5000000000,1,1),
                ('small','photo','preview_2048','previews/photo.webp',12345,2,2),
                ('other',NULL,'hls_proxy','other',800,3,3);",
        )?;
        run_migrations(&mut db)?;
        let check = |conn: &Connection, expected: u64| -> DbResult<()> {
            let sum: i64 = conn.query_row(
                "SELECT COALESCE(SUM(size_bytes),0) FROM lru_cache_entries",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(sum as u64, expected);
            assert_eq!(repo::cache::total_cache_bytes(conn)?, expected);
            Ok(())
        };
        check(&db, 5_000_013_145)?;
        let mut entry = repo::cache::get_cache_entry(&db, "original")?.unwrap();
        entry.size_bytes = 100;
        repo::cache::upsert_cache_entry(&db, &entry)?;
        repo::cache::touch_cache_entry(&db, "original", 42)?;
        check(&db, 13_245)?;
        let tx = db.transaction()?;
        tx.execute("DELETE FROM assets WHERE id='photo'", [])?;
        check(&tx, 800)?;
        tx.rollback()?;
        check(&db, 13_245)?;
        entry.size_bytes = 90_000;
        repo::cache::upsert_cache_entry(&db, &entry)?;
        check(&db, 103_145)?;
        db.execute("DELETE FROM assets WHERE id='photo'", [])?;
        check(&db, 800)?;
        db.execute("DELETE FROM lru_cache_entries", [])?;
        check(&db, 0)?;
        run_migrations(&mut db)?;
        check(&db, 0)
    }

    #[test]
    fn old_split_pairs_keep_the_still_and_recover_the_other_file_without_opening_drives(
    ) -> DbResult<()> {
        use crate::repo::{file_moves, ingest};
        let mut db = legacy_schema(21)?;
        db.execute_batch(
            "INSERT INTO folders(id,name,root_path,is_offline,created_at_ms,updated_at_ms)
             VALUES ('one','Photos','/one',0,1,1),('two','Other','/two',1,1,1);
             INSERT INTO assets(id,folder_id,kind,primary_file_id,capture_at_ms,created_at_ms,updated_at_ms,is_favorite,thumb_rel_path,deleted_at_ms)
             VALUES ('a','two','raw_jpg_stack','r',700,1,1,1,'a.webp',NULL),
                    ('b','one','live_photo','p',750,1,1,1,'b.webp',90);
             INSERT INTO asset_files(id,asset_id,folder_id,rel_path,file_role,mime_type,extension,
                  file_size,mtime_ms,partial_blake3,created_at_ms,updated_at_ms)
             VALUES ('j','a','one','a.jpg','jpeg_companion','image/jpeg','jpg',1234,701,'j',1,1),
                    ('r','a','two','a.cr3','raw','image/x-canon-cr3','cr3',4321,702,'r',1,1),
                    ('p','b','one','b.jpg','primary','image/jpeg','jpg',2345,751,'p',1,1),
                    ('v','b','two','b.mov','live_video','video/quicktime','mov',6543,752,'v',1,1);
             INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
             VALUES('face','a',0.1,0.1,0.2,0.2,0.95,1,'manual',1,1,1);
             CREATE TRIGGER rollback_split BEFORE INSERT ON schema_migrations WHEN NEW.version=24
                BEGIN SELECT RAISE(ABORT,'test rollback'); END;"
        )?;
        let count = |db: &Connection, sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert!(run_migrations(&mut db)
            .unwrap_err()
            .to_string()
            .contains("test rollback"));
        assert_eq!(count(&db, "SELECT count(*) FROM assets")?, 2);
        assert_eq!(
            count(&db, "SELECT count(*) FROM asset_files WHERE asset_id='a'")?,
            2
        );
        db.execute_batch("DROP TRIGGER rollback_split")?;
        for _ in 0..2 {
            run_migrations(&mut db)?;
            assert_eq!(count(&db, "SELECT count(*) FROM assets")?, 4);
            assert_eq!(
                count(&db, "SELECT count(*) FROM assets WHERE deleted_at_ms=90")?,
                2
            );
            assert_eq!(count(&db,"SELECT count(*) FROM assets WHERE folder_id='one' AND kind='photo' AND is_favorite=1 AND thumb_rel_path IS NOT NULL")?,2);
            assert_eq!(count(&db,"SELECT count(*) FROM asset_files af JOIN assets a ON af.asset_id=a.id AND af.folder_id=a.folder_id AND a.primary_file_id=af.id WHERE af.file_role='primary'")?,4);
            assert_eq!(count(&db,"SELECT count(*) FROM assets WHERE folder_id='two' AND kind='video' AND primary_file_id='v'")?,1);
            assert_eq!(count(&db,"SELECT count(*) FROM faces WHERE id='face' AND asset_id='a' AND assigned_by='manual' AND ignored=1")?,1);
            assert_eq!(
                count(&db, "SELECT count(*) FROM pragma_foreign_key_check")?,
                0
            );
            let raw = ingest::get_folder_file_by_rel_path(&db, "two", "a.cr3")?.unwrap();
            assert!(raw.rescan_required);
            assert_eq!(
                (raw.file_size, raw.mtime_ms, raw.partial_blake3.as_str()),
                (4321, 702, "r")
            );
            assert!(file_moves::pending_refreshes(&db)?.is_empty());
        }
        db.execute("UPDATE folders SET is_offline=0", [])?;
        assert_eq!(file_moves::pending_refreshes(&db)?["two"], ["a.cr3"]);
        Ok(())
    }

    #[test]
    fn a_late_upgrade_failure_leaves_the_entire_old_schema_intact() -> DbResult<()> {
        let mut db = legacy_schema(18)?;
        // Fail while recording the final step, after all of its SQL has run.
        db.execute_batch(
            "CREATE TRIGGER fail_upgrade BEFORE INSERT ON schema_migrations
            WHEN NEW.version=24 BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
        )?;
        let err = run_migrations(&mut db).unwrap_err();
        assert!(err.to_string().contains("synthetic failure"), "{err}");
        assert_eq!(
            db.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
                .get::<_, i64>(0))?,
            18
        );
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('faces') WHERE name='ignored'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        db.execute_batch("DROP TRIGGER fail_upgrade;")?;
        run_migrations(&mut db)?;
        db.prepare("SELECT ignored FROM faces")?;
        db.prepare("SELECT content_blake3 FROM asset_files")?;
        assert_eq!(repo::cache::total_cache_bytes(&db)?, 0);
        Ok(())
    }

    #[test]
    fn unknown_or_newer_schemas_stop_before_any_pending_change() -> DbResult<()> {
        for version in [19, 999] {
            let mut db = legacy_schema(18)?;
            db.execute(
                "INSERT INTO schema_migrations VALUES(?1,'another_feature',1)",
                [version],
            )?;
            assert!(matches!(
                run_migrations(&mut db),
                Err(DbError::Migration(_))
            ));
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r
                    .get::<_, i64>(0))?,
                19
            );
        }
        Ok(())
    }

    /// Run only on explicit request. No write-capable handle to the source,
    /// no printed names, paths, search terms or thumbnails. No disk copy.
    #[test]
    #[ignore = "requires TP_READONLY_LIBRARY and space for an in-memory snapshot"]
    fn measure_readonly_upgrade_and_queries() -> DbResult<()> {
        let source = Connection::open_with_flags(
            std::env::var_os("TP_READONLY_LIBRARY").expect("database path"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        source.pragma_update(None, "query_only", "ON")?;
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "temp_store", "MEMORY")?;
        rusqlite::backup::Backup::new(&source, &mut db)?.run_to_completion(
            1024,
            Duration::from_millis(1),
            None,
        )?;
        drop(source);
        db.pragma_update(None, "foreign_keys", "ON")?;
        let inventory = |db: &Connection| {
            db.query_row("SELECT (SELECT count(*) FROM assets),(SELECT count(*) FROM people),(SELECT count(*) FROM faces),(SELECT count(*) FROM vision_embeddings)",
            [],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?)))
        };
        let before = inventory(&db)?;
        let start = Instant::now();
        run_migrations(&mut db)?;
        println!("Upgrade {:?}, item counts {:?}", start.elapsed(), before);
        run_migrations(&mut db)?;
        assert_eq!(before, inventory(&db)?);
        let admin = &RbacScope::AdminAll;
        let start = Instant::now();
        let summary = repo::search::quick_chat_summary(&db, admin)?;
        println!(
            "Quick context {:?}, {} visible",
            start.elapsed(),
            summary.total_assets
        );
        let start = Instant::now();
        let baseline = repo::search::load_library_chat_summary(&db, admin)?;
        let _ = repo::search::list_distinct_gear(&db, admin)?;
        println!("Full overview + gear {:?}", start.elapsed());
        assert_eq!(baseline.total_assets, summary.total_assets);
        assert_eq!(baseline.favorite_count, summary.favorite_count);
        let start = Instant::now();
        let first = repo::people::people_page(&db, admin, "people", "", 100, None)?;
        println!(
            "People page {:?}, returned {}, established {}, small {}",
            start.elapsed(),
            first.items.len(),
            first.total_count,
            first.small_count
        );
        let start = Instant::now();
        let recurring = repo::people::people_page(&db, admin, "recurring", "", 100, None)?;
        println!(
            "Discover {:?}, {} recurring, {} single-photo or stack",
            start.elapsed(),
            recurring.total_count,
            recurring.small_count - recurring.total_count
        );
        assert_eq!(recurring.small_count, first.small_count);
        let start = Instant::now();
        let full = repo::people::list_people(&db, admin)?;
        println!(
            "Original list {:?}, returned {}",
            start.elapsed(),
            full.len()
        );
        assert_eq!(first.visible_count, full.len());
        assert!(first
            .items
            .iter()
            .zip(full.iter().filter(|p| p.is_pinned
                || p.name.as_deref().is_some_and(|n| !n.is_empty())
                || p.face_count >= 6))
            .all(|(p, q)| p.id == q.id));
        let start = Instant::now();
        let sample = repo::people::sample_face_vector_ids_by_person(&db, 8)?;
        println!(
            "Profiles with sample slots {}, sampling {:?}",
            sample.len(),
            start.elapsed()
        );
        let start = Instant::now();
        let mut pairs = Vec::new();
        let mut stmt=db.prepare("SELECT f.bbox_x,f.bbox_y,f.bbox_w,f.bbox_h,b.bbox_x,b.bbox_y,b.bbox_w,b.bbox_h FROM faces f JOIN faces b ON b.asset_id=f.asset_id AND f.person_id=b.person_id AND b.id>f.id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let mut v = [0f64; 8];
            for (i, n) in v.iter_mut().enumerate() {
                *n = r.get(i)?;
            }
            let [x, y, w, h, x2, y2, w2, h2] = v;
            let intersection = ((x + w).min(x2 + w2) - x.max(x2)).max(0.0)
                * ((y + h).min(y2 + h2) - y.max(y2)).max(0.0);
            pairs.push(intersection / (w * h + w2 * h2 - intersection).max(1e-9));
        }
        println!(
            "Co-occurring assignments {} pairs. High overlap {}, low overlap {}. Scan {:?}",
            pairs.len(),
            pairs.iter().filter(|i| **i > 0.5).count(),
            pairs.iter().filter(|i| **i < 0.05).count(),
            start.elapsed()
        );
        Ok(())
    }
}
