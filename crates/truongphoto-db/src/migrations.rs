use crate::error::DbResult;
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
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
];

/// Creates `schema_migrations` if missing and applies all pending migrations atomically.
///
/// Safe to invoke on every database open (already-applied versions are skipped).
pub fn run_migrations(conn: &mut Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version       INTEGER PRIMARY KEY,
            name          TEXT NOT NULL,
            applied_at_ms INTEGER NOT NULL
        );",
    )?;

    for migration in MIGRATIONS {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE version = ?1",
                params![migration.version],
                |row| row.get(0),
            )
            .optional()?;

        if existing.is_some() {
            continue;
        }

        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
            params![
                migration.version,
                migration.name,
                Utc::now().timestamp_millis()
            ],
        )?;
        tx.commit()?;
        info!(
            version = migration.version,
            name = migration.name,
            "applied database migration"
        );
    }

    Ok(())
}
