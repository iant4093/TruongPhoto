//! Library records that hold full paths into the TruongPhoto folder, brought in line after the
//! folder moved to the shared layout (see `truongphoto_core::layout`).

use crate::error::DbResult;
use crate::repo::settings::{get_setting_json, set_setting_json, KEY_APP_SETTINGS};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;
use truongphoto_core::layout::rebase_path;
use truongphoto_core::process::normalize_folder_path;

/// Settings that hold a folder of the TruongPhoto folder.
const PATH_SETTINGS: &[&str] = &[
    "managed_uploads_dir",
    "thumbnails_dir",
    "cache_dir",
    "backup_dir",
    "map_pmtiles_dir",
];

/// What [`adopt_moved_folders`] changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AdoptedPaths {
    pub settings: usize,
    pub folders: usize,
    pub models: usize,
}

impl AdoptedPaths {
    pub fn is_empty(&self) -> bool {
        self.settings == 0 && self.folders == 0 && self.models == 0
    }
}

/// Points settings, the uploads folder record (and any library folder inside a moved folder) and
/// downloaded models at their new places. `moves` lists `(old, new)` folders; one is applied only
/// once the old folder is gone and the new one exists, so this is safe to run on every start
/// and does nothing while a move hasn't happened. All in one transaction.
pub fn adopt_moved_folders(
    conn: &mut Connection,
    moves: &[(PathBuf, PathBuf)],
) -> DbResult<AdoptedPaths> {
    let moves: Vec<&(PathBuf, PathBuf)> = moves
        .iter()
        .filter(|(old, new)| old.symlink_metadata().is_err() && new.exists())
        .collect();
    let mut adopted = AdoptedPaths::default();
    if moves.is_empty() {
        return Ok(adopted);
    }
    let rebase = |path: &str| {
        moves
            .iter()
            .find_map(|(old, new)| rebase_path(path, old, new))
    };

    let tx = conn.transaction()?;

    if let Some(raw) = get_setting_json(&tx, KEY_APP_SETTINGS)? {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(object) = value.as_object_mut() {
                for key in PATH_SETTINGS {
                    let next = object.get(*key).and_then(|v| v.as_str()).and_then(&rebase);
                    if let Some(next) = next {
                        object.insert((*key).to_string(), serde_json::Value::String(next));
                        adopted.settings += 1;
                    }
                }
            }
            if adopted.settings > 0 {
                set_setting_json(&tx, KEY_APP_SETTINGS, &value.to_string())?;
            }
        }
    }

    let folders: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT id, root_path FROM folders")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, root_path) in folders {
        let Some(next) = rebase(&root_path) else {
            continue;
        };
        let next = normalize_folder_path(&next);
        let taken: Option<String> = tx
            .query_row(
                "SELECT id FROM folders WHERE root_path = ?1 AND id <> ?2",
                params![next, id],
                |row| row.get(0),
            )
            .optional()?;
        if taken.is_some() {
            // Another record already has the new place (made by a version that ran in between);
            // leave both as they are rather than merge them here.
            tracing::warn!(folder = %id, "a folder record already uses the moved path");
            continue;
        }
        tx.execute(
            "UPDATE folders SET root_path = ?1 WHERE id = ?2",
            params![next, id],
        )?;
        adopted.folders += 1;
    }

    let models: Vec<(String, String)> = {
        let mut stmt =
            tx.prepare("SELECT model_id, local_dir FROM ai_models WHERE local_dir IS NOT NULL")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, local_dir) in models {
        if let Some(next) = rebase(&local_dir) {
            tx.execute(
                "UPDATE ai_models SET local_dir = ?1 WHERE model_id = ?2",
                params![next, id],
            )?;
            adopted.models += 1;
        }
    }

    tx.commit()?;
    Ok(adopted)
}
