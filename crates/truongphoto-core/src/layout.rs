//! The one-time move of the TruongPhoto folder to the shared layout of the Truong apps:
//! the library, uploads and everything that can't be rebuilt quickly go in `data`, thumbnails and
//! other caches in `cache`, and the error log in `logs`.
//!
//! Every item is renamed in place on the same drive, never copied: a rename is instant, needs no
//! extra space and leaves each photo file untouched. The library database is moved last, and
//! where it sits decides which layout the app uses ([`StoragePaths::from_data_dir`]), so a move
//! that stops partway is undone, or finished on the next start, and is never half used.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::StoragePaths;

/// Items of the old layout and where each goes, relative to the TruongPhoto folder. The library
/// database goes last (see [`DATABASE_MOVES`]).
pub const FOLDER_MOVES: &[(&str, &str)] = &[
    ("uploads", "data/uploads"),
    ("backups", "data/backups"),
    ("maps", "data/maps"),
    ("vectors", "data/vectors"),
    ("models", "data/models"),
    ("thumbnails", "cache/thumbnails"),
    ("startup-error.log", "logs/errors.log"),
];

/// The library database and its write-ahead files, moved together once everything else is in place.
pub const DATABASE_MOVES: &[(&str, &str)] = &[
    ("library.db-wal", "data/library.db-wal"),
    ("library.db-shm", "data/library.db-shm"),
    ("library.db", "data/library.db"),
];

/// Where the copy of the library taken just before the move is kept, inside the new `data`
/// folder, and for how long.
pub const PRE_MOVE_COPY_DIR: &str = "data/backups/before-folder-move";
pub const PRE_MOVE_COPY_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A library bigger than this is not copied before the move (the rolling backups cover it).
const PRE_MOVE_COPY_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// What a move did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LayoutMove {
    /// Items renamed, as `(from, to)` absolute paths, in the order they were moved.
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Files counted in the uploads folder before and after (equal, or the move was undone).
    pub uploads_files: u64,
    /// Files counted in the thumbnails folder before and after.
    pub thumbnail_files: u64,
    /// Whether a copy of the library was kept in [`PRE_MOVE_COPY_DIR`].
    pub kept_copy: bool,
}

impl LayoutMove {
    /// Whether anything was moved.
    pub fn is_empty(&self) -> bool {
        self.moved.is_empty()
    }

    /// Puts everything back where it was, newest first. Returns the items that couldn't be put
    /// back (empty when all went back).
    pub fn undo(&self) -> Vec<(PathBuf, PathBuf)> {
        let mut stuck = Vec::new();
        for (from, to) in self.moved.iter().rev() {
            if crate::process::rename_with_windows_retry(to, from).is_err() {
                stuck.push((from.clone(), to.clone()));
            }
        }
        stuck
    }
}

/// Why a move didn't happen. In every case the folder is as it was before.
#[derive(Debug)]
pub enum LayoutMoveError {
    /// Something already sits where an item would go (not an empty folder).
    InTheWay(PathBuf),
    /// A count after the move didn't match the count before.
    CountMismatch {
        folder: PathBuf,
        before: u64,
        after: u64,
    },
    /// A rename failed (a file in use, for example); everything done was put back.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A rename failed and some items couldn't be put back either; listed as `(old, new)`.
    UndoFailed {
        error: Box<LayoutMoveError>,
        stuck: Vec<(PathBuf, PathBuf)>,
    },
}

impl std::fmt::Display for LayoutMoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InTheWay(path) => write!(f, "{} is already there", path.display()),
            Self::CountMismatch {
                folder,
                before,
                after,
            } => write!(
                f,
                "{} had {before} files before the move and {after} after",
                folder.display()
            ),
            Self::Io { path, source } => write!(f, "could not move {}: {source}", path.display()),
            Self::UndoFailed { error, stuck } => {
                write!(f, "{error}; could not put back:")?;
                for (old, new) in stuck {
                    write!(f, " {} (now at {})", old.display(), new.display())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for LayoutMoveError {}

/// Whether `root` still uses the old layout (the library database at the top).
pub fn is_legacy_layout(root: &Path) -> bool {
    root.join("library.db").is_file() && !root.join("data").join("library.db").exists()
}

/// When `root` still uses the old layout but part of it already sits in the new one (a move cut
/// short that couldn't be finished), the moved item that holds files while its old place is
/// missing or empty. The old layout must not be opened then: its folders would be made again
/// empty, and every photo in them would look deleted.
pub fn half_moved_item(root: &Path) -> Option<PathBuf> {
    if !is_legacy_layout(root) {
        return None;
    }
    for (from, to) in FOLDER_MOVES {
        let (from, to) = (root.join(from), root.join(to));
        if to.is_dir() && !is_empty_dir(&to) && (!from.exists() || is_empty_dir(&from)) {
            return Some(to);
        }
    }
    let wal = root.join("data").join("library.db-wal");
    if file_len(&wal) > 0 && !root.join("library.db-wal").exists() {
        return Some(wal);
    }
    None
}

/// Moves `root` from the old layout to the shared one, once. Does nothing when it already uses the
/// new layout (or holds no library yet). On any failure everything is put back and the app goes on
/// with the old layout; the next start tries again.
pub fn move_to_shared_layout(root: &Path) -> Result<LayoutMove, LayoutMoveError> {
    let mut report = LayoutMove::default();
    if !is_legacy_layout(root) {
        return Ok(report);
    }

    let uploads = root.join("uploads");
    let thumbnails = root.join("thumbnails");
    let present = |rel: &str| root.join(rel).symlink_metadata().is_ok();

    // The old start-up error log joins the new error log when that already exists (it is made as
    // soon as anything is logged, such as a move that couldn't run), so it never blocks the move.
    merge_old_error_log(root);

    // Check every destination first: nothing is moved unless everything can be. An item that
    // isn't there (moved by a start that stopped partway, or never made) is skipped.
    for (from, to) in FOLDER_MOVES.iter().chain(DATABASE_MOVES) {
        if !present(from) || (*from == OLD_ERROR_LOG && root.join(to).exists()) {
            continue;
        }
        let (from, to) = (root.join(from), root.join(to));
        if to.symlink_metadata().is_ok() {
            if is_empty_dir(&to) {
                // An empty folder made ahead of time: take its place.
                let _ = std::fs::remove_dir(&to);
            } else if is_empty_dir(&from) {
                // Already moved by a start that stopped partway (the old folder was made again
                // empty): keep the moved one.
                let _ = std::fs::remove_dir(&from);
            } else {
                return Err(LayoutMoveError::InTheWay(to));
            }
        }
    }

    // A folder already moved by a start that stopped partway counts where it is now.
    let new_uploads = root.join("data").join("uploads");
    let new_thumbnails = root.join("cache").join("thumbnails");
    report.uploads_files = count_files(&uploads) + count_files(&new_uploads);
    report.thumbnail_files = count_files(&thumbnails) + count_files(&new_thumbnails);
    let db_bytes = file_len(&root.join("library.db"));
    // The write-ahead file may already be in `data` after a start that stopped between the two.
    let wal_bytes = file_len(&root.join("library.db-wal"))
        + file_len(&root.join("data").join("library.db-wal"));

    // A copy of the library from just before the move, kept for a month. Taken before anything
    // moves, so it is the library exactly as the previous version left it.
    report.kept_copy = keep_pre_move_copy(root, db_bytes + wal_bytes);

    let plan: Vec<(PathBuf, PathBuf)> = FOLDER_MOVES
        .iter()
        .chain(DATABASE_MOVES)
        .filter(|(from, to)| present(from) && !(*from == OLD_ERROR_LOG && root.join(to).exists()))
        .map(|(from, to)| (root.join(from), root.join(to)))
        .collect();
    for (from, to) in plan {
        if let Some(parent) = to.parent() {
            if let Err(source) = std::fs::create_dir_all(parent) {
                return Err(undo_after(
                    &report,
                    LayoutMoveError::Io {
                        path: parent.to_path_buf(),
                        source,
                    },
                ));
            }
        }
        if let Err(source) = crate::process::rename_with_windows_retry(&from, &to) {
            return Err(undo_after(
                &report,
                LayoutMoveError::Io { path: from, source },
            ));
        }
        report.moved.push((from, to));
    }

    // A rename can't lose files, but this is the photo library: check before using it.
    let checks = [
        (
            new_uploads.clone(),
            report.uploads_files,
            count_files(&new_uploads),
        ),
        (
            new_thumbnails.clone(),
            report.thumbnail_files,
            count_files(&new_thumbnails),
        ),
        (
            root.join("data").join("library.db"),
            db_bytes,
            file_len(&root.join("data").join("library.db")),
        ),
        (
            root.join("data").join("library.db-wal"),
            wal_bytes,
            file_len(&root.join("data").join("library.db-wal")),
        ),
    ];
    for (folder, before, after) in checks {
        if before != after {
            return Err(undo_after(
                &report,
                LayoutMoveError::CountMismatch {
                    folder,
                    before,
                    after,
                },
            ));
        }
    }
    Ok(report)
}

/// Written in the TruongPhoto folder once it uses the shared layout and the library opened
/// there. TruongLauncher reads it to know the move is done.
pub const LAYOUT_FILE: &str = "layout.json";
/// Bump only when a later release changes the layout again.
pub const LAYOUT_VERSION: u32 = 1;

/// Records that `root` uses the shared layout (`layout.json`), unless it already says so. Call
/// only after the library opened from `data/`.
pub fn mark_layout_done(root: &Path) -> std::io::Result<()> {
    let path = root.join(LAYOUT_FILE);
    let current = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| v.get("version").and_then(serde_json::Value::as_u64))
        .is_some_and(|v| v >= u64::from(LAYOUT_VERSION));
    if current {
        return Ok(());
    }
    let moved_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let body = serde_json::json!({
        "version": LAYOUT_VERSION,
        "moved_at": moved_at,
        "backups": [],
    });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&body)?)?;
    crate::process::rename_with_windows_retry(&tmp, &path)
}

/// Deletes the pre-move copy of the library once it is older than [`PRE_MOVE_COPY_KEEP`].
pub fn remove_old_pre_move_copy(root: &Path) {
    let dir = root.join(PRE_MOVE_COPY_DIR);
    let Ok(meta) = std::fs::metadata(&dir) else {
        return;
    };
    let age = meta
        .modified()
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok());
    if age.is_some_and(|age| age >= PRE_MOVE_COPY_KEEP) {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The folders of the old layout and their places in the new one, for settings and records that
/// hold full paths (see [`StoragePaths::legacy`]).
pub fn moved_folders(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let old = StoragePaths::legacy(root.to_path_buf());
    let new = StoragePaths::shared(root.to_path_buf());
    vec![
        (old.managed_uploads_dir, new.managed_uploads_dir),
        (old.thumbnails_dir, new.thumbnails_dir),
        (old.backup_dir, new.backup_dir),
        (old.map_pmtiles_dir, new.map_pmtiles_dir),
        (old.models_dir, new.models_dir),
        (old.vectors_dir, new.vectors_dir),
    ]
}

/// `path` with its `from` prefix replaced by `to`, when `path` is `from` or inside it. Compares
/// the way the system does (ignoring case on Windows and macOS).
pub fn rebase_path(path: &str, from: &Path, to: &Path) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let cmp = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        let s = s.trim_end_matches('/').to_string();
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let (p, f) = (cmp(path), cmp(from));
    if p == f {
        return Some(to.to_string_lossy().into_owned());
    }
    let rest = p.strip_prefix(&format!("{f}/"))?;
    // Keep the original spelling of the part inside the folder.
    let original = path.to_string_lossy().replace('\\', "/");
    let tail = &original[original.len() - rest.len()..];
    let mut out = to.to_path_buf();
    for part in tail.split('/').filter(|s| !s.is_empty()) {
        out.push(part);
    }
    Some(out.to_string_lossy().into_owned())
}

fn undo_after(report: &LayoutMove, error: LayoutMoveError) -> LayoutMoveError {
    let stuck = report.undo();
    if stuck.is_empty() {
        error
    } else {
        LayoutMoveError::UndoFailed {
            error: Box::new(error),
            stuck,
        }
    }
}

/// The error log of versions before the shared layout, moved to `logs/errors.log`.
const OLD_ERROR_LOG: &str = "startup-error.log";

/// When `logs/errors.log` already exists, adds the old start-up error log to its end and deletes
/// the old file (best effort: a log that can't be merged stays where it is and is left alone).
fn merge_old_error_log(root: &Path) {
    let old = root.join(OLD_ERROR_LOG);
    let new = root.join("logs").join("errors.log");
    if !old.is_file() || !new.is_file() {
        return;
    }
    let merged = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let text = std::fs::read(&old)?;
        if !text.is_empty() {
            let mut file = std::fs::OpenOptions::new().append(true).open(&new)?;
            file.write_all(&text)?;
            if !text.ends_with(b"\n") {
                file.write_all(b"\n")?;
            }
        }
        Ok(())
    })();
    if merged.is_ok() {
        let _ = std::fs::remove_file(&old);
    }
}

fn keep_pre_move_copy(root: &Path, bytes: u64) -> bool {
    if bytes == 0 || bytes > PRE_MOVE_COPY_MAX_BYTES {
        return false;
    }
    // Made under the old backups folder, so it moves into `data` with it. When that folder was
    // already moved by a start that stopped partway, made in its new place instead.
    let moved_backups = root.join("data").join("backups");
    let dir = if !root.join("backups").exists() && moved_backups.is_dir() {
        root.join(PRE_MOVE_COPY_DIR)
    } else {
        root.join("backups").join("before-folder-move")
    };
    if dir.join("library.db").is_file() && dir.starts_with(&moved_backups) {
        // Kept by the start that began the move: that one is the library as it was before.
        return true;
    }
    let copy = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        for name in ["library.db", "library.db-wal"] {
            let from = root.join(name);
            if from.is_file() {
                let to = dir.join(name);
                std::fs::copy(&from, &to)?;
                if file_len(&to) != file_len(&from) {
                    return Err(std::io::Error::other("copy is incomplete"));
                }
            }
        }
        Ok(())
    };
    match copy() {
        Ok(()) => true,
        Err(_) => {
            let _ = std::fs::remove_dir_all(&dir);
            // The backups folder may have been made just for the copy.
            let _ = std::fs::remove_dir(root.join("backups"));
            false
        }
    }
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Files under `dir`, at any depth (symlinks are counted, not followed).
fn count_files(dir: &Path) -> u64 {
    let mut count = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(_) => count += 1,
                Err(_) => {}
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!("tp-layout-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, rel: &str, body: &[u8]) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        fn read(&self, rel: &str) -> Vec<u8> {
            std::fs::read(self.0.join(rel)).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn old_layout(name: &str) -> Root {
        let root = Root::new(name);
        root.write("library.db", b"sqlite library");
        root.write("library.db-wal", b"wal");
        for i in 0..25 {
            root.write(&format!("uploads/2026/12/IMG_{i}.jpg"), b"photo");
            root.write(&format!("thumbnails/ab/cd/{i}.webp"), b"thumb");
        }
        root.write("backups/library-20261201.db", b"snapshot");
        root.write("maps/world.pmtiles", b"map");
        root.write("vectors/faces.f16", b"vectors");
        root.write("models/siglip2/model.onnx", b"model");
        root.write("cache/previews/ab/x.webp", b"preview");
        root.write("startup-error.log", b"[1] failed\n");
        root
    }

    #[test]
    fn moves_everything_once_and_keeps_every_file() {
        let root = old_layout("move");
        assert!(is_legacy_layout(&root.0));
        let report = move_to_shared_layout(&root.0).expect("move");
        assert_eq!(report.uploads_files, 25);
        assert_eq!(report.thumbnail_files, 25);
        assert!(report.kept_copy);
        assert!(!is_legacy_layout(&root.0));

        assert_eq!(root.read("data/library.db"), b"sqlite library");
        assert_eq!(root.read("data/library.db-wal"), b"wal");
        assert_eq!(root.read("data/uploads/2026/12/IMG_7.jpg"), b"photo");
        assert_eq!(root.read("cache/thumbnails/ab/cd/7.webp"), b"thumb");
        assert_eq!(root.read("cache/previews/ab/x.webp"), b"preview");
        assert_eq!(root.read("data/backups/library-20261201.db"), b"snapshot");
        assert_eq!(root.read("data/maps/world.pmtiles"), b"map");
        assert_eq!(root.read("data/vectors/faces.f16"), b"vectors");
        assert_eq!(root.read("data/models/siglip2/model.onnx"), b"model");
        assert_eq!(root.read("logs/errors.log"), b"[1] failed\n");
        assert_eq!(
            root.read(&format!("{PRE_MOVE_COPY_DIR}/library.db")),
            b"sqlite library"
        );
        for old in ["library.db", "uploads", "thumbnails", "models", "vectors"] {
            assert!(!root.0.join(old).exists(), "{old} left behind");
        }

        // A second start changes nothing.
        let again = move_to_shared_layout(&root.0).expect("second run");
        assert!(again.is_empty());
        assert_eq!(
            StoragePaths::from_data_dir(root.0.clone()),
            StoragePaths::shared(root.0.clone())
        );
    }

    #[test]
    fn a_new_install_is_left_alone() {
        let root = Root::new("fresh");
        assert!(move_to_shared_layout(&root.0).unwrap().is_empty());
        assert_eq!(
            StoragePaths::from_data_dir(root.0.clone()),
            StoragePaths::shared(root.0.clone())
        );
    }

    #[test]
    fn nothing_moves_when_something_is_in_the_way() {
        let root = old_layout("blocked");
        root.write("data/uploads/other.jpg", b"someone else's");
        let err = move_to_shared_layout(&root.0).unwrap_err();
        assert!(matches!(err, LayoutMoveError::InTheWay(_)), "{err}");
        assert!(is_legacy_layout(&root.0));
        assert_eq!(root.read("library.db"), b"sqlite library");
        assert_eq!(root.read("uploads/2026/12/IMG_0.jpg"), b"photo");
        assert_eq!(root.read("thumbnails/ab/cd/0.webp"), b"thumb");
        assert_eq!(
            StoragePaths::from_data_dir(root.0.clone()),
            StoragePaths::legacy(root.0.clone())
        );
    }

    #[test]
    fn empty_new_folders_dont_block_the_move() {
        let root = old_layout("empty-new");
        std::fs::create_dir_all(root.0.join("data/uploads")).unwrap();
        std::fs::create_dir_all(root.0.join("cache/thumbnails")).unwrap();
        move_to_shared_layout(&root.0).expect("move");
        assert_eq!(root.read("data/uploads/2026/12/IMG_3.jpg"), b"photo");
        assert_eq!(root.read("cache/thumbnails/ab/cd/3.webp"), b"thumb");
    }

    #[test]
    fn a_failed_step_puts_everything_back() {
        let root = old_layout("undo");
        // The error log goes last of the folders: a file named `logs` stops it after every folder
        // has moved, so all of them must go back.
        root.write("logs", b"not a folder");
        let err = move_to_shared_layout(&root.0).unwrap_err();
        assert!(matches!(err, LayoutMoveError::Io { .. }), "{err}");
        assert!(is_legacy_layout(&root.0));
        assert_eq!(root.read("library.db"), b"sqlite library");
        assert_eq!(root.read("uploads/2026/12/IMG_24.jpg"), b"photo");
        assert_eq!(root.read("thumbnails/ab/cd/24.webp"), b"thumb");
        assert_eq!(root.read("models/siglip2/model.onnx"), b"model");
        assert_eq!(root.read("backups/library-20261201.db"), b"snapshot");
        assert_eq!(root.read("startup-error.log"), b"[1] failed\n");
        assert!(!root.0.join("cache/thumbnails").exists());
        assert!(!root.0.join("data/uploads").exists());
        assert_eq!(
            StoragePaths::from_data_dir(root.0.clone()),
            StoragePaths::legacy(root.0.clone())
        );
    }

    #[test]
    fn a_move_cut_short_is_finished_on_the_next_start() {
        let root = old_layout("resume");
        // A start stopped right after moving uploads and thumbnails; the old layout then made
        // an empty uploads folder again.
        std::fs::create_dir_all(root.0.join("data")).unwrap();
        std::fs::create_dir_all(root.0.join("cache")).unwrap();
        std::fs::rename(root.0.join("uploads"), root.0.join("data/uploads")).unwrap();
        std::fs::rename(root.0.join("thumbnails"), root.0.join("cache/thumbnails")).unwrap();
        std::fs::create_dir_all(root.0.join("uploads")).unwrap();

        let report = move_to_shared_layout(&root.0).expect("finish the move");
        assert_eq!(report.uploads_files, 25);
        assert_eq!(report.thumbnail_files, 25);
        assert!(!is_legacy_layout(&root.0));
        assert!(!root.0.join("uploads").exists());
        assert_eq!(root.read("data/uploads/2026/12/IMG_9.jpg"), b"photo");
        assert_eq!(root.read("cache/thumbnails/ab/cd/9.webp"), b"thumb");
        assert_eq!(root.read("data/library.db"), b"sqlite library");
    }

    #[test]
    fn a_move_cut_short_after_the_backups_moved_is_finished() {
        let root = old_layout("resume-backups");
        // The first start kept its copy in backups/, then stopped after uploads, backups and
        // maps had moved.
        assert!(keep_pre_move_copy(&root.0, 20));
        std::fs::create_dir_all(root.0.join("data")).unwrap();
        for (from, to) in [
            ("uploads", "data/uploads"),
            ("backups", "data/backups"),
            ("maps", "data/maps"),
        ] {
            std::fs::rename(root.0.join(from), root.0.join(to)).unwrap();
        }
        assert!(half_moved_item(&root.0).is_some());

        let report = move_to_shared_layout(&root.0).expect("finish the move");
        assert!(report.kept_copy);
        assert_eq!(report.uploads_files, 25);
        assert!(!is_legacy_layout(&root.0));
        assert!(half_moved_item(&root.0).is_none());
        assert!(!root.0.join("backups").exists());
        assert_eq!(root.read("data/backups/library-20261201.db"), b"snapshot");
        assert_eq!(
            root.read(&format!("{PRE_MOVE_COPY_DIR}/library.db")),
            b"sqlite library"
        );
        assert_eq!(root.read("data/uploads/2026/12/IMG_9.jpg"), b"photo");
        assert_eq!(root.read("data/maps/world.pmtiles"), b"map");
        assert_eq!(root.read("data/library.db"), b"sqlite library");
    }

    #[test]
    fn an_old_error_log_joins_the_new_one() {
        let root = old_layout("error-log");
        // Made by the new error log before the move could run.
        root.write("logs/errors.log", b"[2] could not move\n");
        move_to_shared_layout(&root.0).expect("move");
        assert!(!root.0.join("startup-error.log").exists());
        assert_eq!(
            root.read("logs/errors.log"),
            b"[2] could not move\n[1] failed\n"
        );
        assert_eq!(root.read("data/library.db"), b"sqlite library");
    }

    #[test]
    fn a_stray_new_folder_is_not_a_half_move() {
        let root = old_layout("stray");
        root.write("data/uploads/other.jpg", b"someone else's");
        assert!(half_moved_item(&root.0).is_none());
        std::fs::remove_dir_all(root.0.join("uploads")).unwrap();
        assert_eq!(half_moved_item(&root.0), Some(root.0.join("data/uploads")));
    }

    #[test]
    fn layout_file_is_written_once() {
        let root = Root::new("layout-file");
        mark_layout_done(&root.0).unwrap();
        let first = root.read(LAYOUT_FILE);
        let v: serde_json::Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(v["version"], 1);
        mark_layout_done(&root.0).unwrap();
        assert_eq!(root.read(LAYOUT_FILE), first);
    }

    #[test]
    fn undo_puts_moved_items_back() {
        let root = old_layout("manual-undo");
        let report = move_to_shared_layout(&root.0).expect("move");
        assert!(report.undo().is_empty());
        assert!(is_legacy_layout(&root.0));
        assert_eq!(root.read("uploads/2026/12/IMG_1.jpg"), b"photo");
        assert_eq!(root.read("library.db"), b"sqlite library");
    }

    #[test]
    fn rebases_paths_inside_moved_folders_only() {
        let from = Path::new("/home/u/TruongPhoto/uploads");
        let to = Path::new("/home/u/TruongPhoto/data/uploads");
        assert_eq!(
            rebase_path("/home/u/TruongPhoto/uploads", from, to).as_deref(),
            Some("/home/u/TruongPhoto/data/uploads")
        );
        assert_eq!(
            rebase_path("/home/u/TruongPhoto/uploads/", from, to).as_deref(),
            Some("/home/u/TruongPhoto/data/uploads")
        );
        // Joined with the system's separator (a backslash on Windows).
        assert_eq!(
            rebase_path("/home/u/TruongPhoto/uploads/Phone/2026", from, to),
            Some(to.join("Phone").join("2026").to_string_lossy().into_owned())
        );
        assert_eq!(
            rebase_path("/home/u/TruongPhoto/uploads-old", from, to),
            None
        );
        assert_eq!(rebase_path("/Volumes/Photos", from, to), None);
        assert_eq!(rebase_path("", from, to), None);
    }

    #[test]
    fn old_pre_move_copies_are_removed_after_a_month_only() {
        let root = old_layout("copy-age");
        move_to_shared_layout(&root.0).expect("move");
        remove_old_pre_move_copy(&root.0);
        assert!(root.0.join(PRE_MOVE_COPY_DIR).exists());
    }
}
