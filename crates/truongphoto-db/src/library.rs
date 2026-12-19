//! Opening the library at start: the one-time move to the shared folder layout first, then the
//! database, then the records that hold full paths.

use crate::{repo, DbHandle, DbResult};
use std::path::PathBuf;
use truongphoto_core::layout::{self, LayoutMove};
use truongphoto_core::StoragePaths;

/// The opened library and how the folder move went.
pub struct OpenedLibrary {
    pub db: DbHandle,
    pub paths: StoragePaths,
    /// What moved this start (empty when nothing had to).
    pub moved: LayoutMove,
    /// Why the move didn't happen this start, when it couldn't; the old layout is used meanwhile.
    pub move_error: Option<String>,
}

/// Moves the TruongPhoto folder `root` to the shared layout if it still uses the old one, opens
/// the library and brings path records in line. When the moved library can't be opened, or its
/// records can't be updated, the move is undone and the library opens where it was.
pub async fn open_library(root: PathBuf) -> DbResult<OpenedLibrary> {
    let (moved, mut move_error) = match layout::move_to_shared_layout(&root) {
        Ok(moved) => (moved, None),
        Err(err @ layout::LayoutMoveError::UndoFailed { .. }) => {
            // Part of the folder is in the new layout and part in the old: opening either would
            // show photos as missing, so stop here (the desktop shows its start-up error).
            tracing::error!(error = %err, "the TruongPhoto folder is half moved to the new layout");
            return Err(half_moved_error(&err.to_string()));
        }
        Err(err) => {
            tracing::error!(error = %err, "could not move the TruongPhoto folder to the new layout; using it as it is");
            (LayoutMove::default(), Some(err.to_string()))
        }
    };
    if let Some(item) = layout::half_moved_item(&root) {
        let detail = format!(
            "{} is already in the new layout but the rest isn't ({})",
            item.display(),
            move_error.as_deref().unwrap_or("the move didn't finish")
        );
        tracing::error!(
            detail,
            "the TruongPhoto folder is half moved to the new layout"
        );
        return Err(half_moved_error(&detail));
    }
    if !moved.is_empty() {
        tracing::info!(
            items = moved.moved.len(),
            uploads = moved.uploads_files,
            thumbnails = moved.thumbnail_files,
            kept_copy = moved.kept_copy,
            "moved the TruongPhoto folder to the new layout"
        );
    }

    match open_and_adopt(&root).await {
        Ok((db, paths)) => {
            layout::remove_old_pre_move_copy(&root);
            if !layout::is_legacy_layout(&root) {
                if let Err(err) = layout::mark_layout_done(&root) {
                    tracing::error!(error = %err, "could not write layout.json");
                }
            }
            Ok(OpenedLibrary {
                db,
                paths,
                moved,
                move_error,
            })
        }
        Err(err) if !moved.is_empty() => {
            tracing::error!(error = %err, "the moved library didn't open; moving it back");
            let stuck = moved.undo();
            if !stuck.is_empty() {
                return Err(err);
            }
            move_error = Some(format!("the moved library didn't open: {err}"));
            let (db, paths) = open_and_adopt(&root).await?;
            Ok(OpenedLibrary {
                db,
                paths,
                moved: LayoutMove::default(),
                move_error,
            })
        }
        Err(err) => Err(err),
    }
}

fn half_moved_error(detail: &str) -> crate::DbError {
    crate::DbError::Io(std::io::Error::other(format!(
        "the TruongPhoto folder was only partly moved to its new layout, so the library was not \
         opened (nothing was deleted): {detail}"
    )))
}

async fn open_and_adopt(root: &std::path::Path) -> DbResult<(DbHandle, StoragePaths)> {
    let paths = StoragePaths::from_data_dir(root.to_path_buf());
    paths.ensure_dirs()?;
    let db = DbHandle::open(&paths.db_path)?;
    // Folder records are stored with links resolved (`/private/var/…` for `/var/…` on a Mac),
    // so match the folder both as given and resolved.
    let mut moves = layout::moved_folders(root);
    if let Ok(resolved) = std::fs::canonicalize(root) {
        let resolved = PathBuf::from(truongphoto_core::process::normalize_folder_path(
            &resolved.to_string_lossy(),
        ));
        if resolved != root {
            moves.extend(layout::moved_folders(&resolved));
        }
    }
    let checked = db
        .write(move |conn| {
            // Read first: a library that can't be read is put back before anything is changed.
            let photos: i64 =
                conn.query_row("SELECT COUNT(*) FROM assets", [], |row| row.get(0))?;
            let adopted = repo::layout::adopt_moved_folders(conn, &moves)?;
            Ok((adopted, photos))
        })
        .await;
    match checked {
        Ok((adopted, photos)) => {
            if !adopted.is_empty() {
                tracing::info!(
                    settings = adopted.settings,
                    folders = adopted.folders,
                    models = adopted.models,
                    photos,
                    "updated library records for the new folder layout"
                );
            }
            Ok((db, paths))
        }
        Err(err) => {
            let _ = db.shutdown().await;
            Err(err)
        }
    }
}
