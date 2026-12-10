use crate::ingest::scanner::ingest_single_file;
use crate::state::AppState;
use notify::{
    event::{EventKind, ModifyKind},
    Event, RecommendedWatcher, RecursiveMode, Watcher,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use truongphoto_core::RbacScope;
use truongphoto_core::WsServerEvent;
use truongphoto_db::repo;
use truongphoto_media::classify::{classify_path, is_ignored_entry};

const WATCHER_DEBOUNCE: Duration = Duration::from_millis(500);

struct FolderWatchEntry {
    cancel: CancellationToken,
    _watcher: RecommendedWatcher,
}

/// Manages OS-native filesystem watchers (`notify`) per watched folder with 500ms debouncing
/// and automatic fallback to incremental folder scans on `Flag::Rescan` or buffer overflows.
pub struct FolderWatcherManager {
    watchers: Mutex<HashMap<String, FolderWatchEntry>>,
}

impl Default for FolderWatcherManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderWatcherManager {
    pub fn new() -> Self {
        Self {
            watchers: Mutex::new(HashMap::new()),
        }
    }

    /// Registers watchers for all existing watched folders in SQLite on server startup.
    pub async fn start_existing_folders(&self, state: &Arc<AppState>) {
        let folders = match state
            .db
            .read(|conn| repo::folders::list_folders(conn, &RbacScope::AdminAll))
            .await
        {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "failed to load watched folders for FS watcher startup");
                return;
            }
        };

        for folder in folders {
            self.watch_folder(state, folder.id, PathBuf::from(folder.root_path));
        }
    }

    /// Ensures a filesystem watcher is running for `folder_id` without tearing down an existing one.
    pub fn ensure_watched(&self, state: &Arc<AppState>, folder_id: String, root_path: PathBuf) {
        if self.watchers.lock().contains_key(&folder_id) {
            return;
        }
        self.watch_folder(state, folder_id, root_path);
    }

    /// Starts or replaces the filesystem watcher for `folder_id` at `root_path`.
    pub fn watch_folder(&self, state: &Arc<AppState>, folder_id: String, root_path: PathBuf) {
        self.unwatch_folder(&folder_id);

        if !root_path.is_dir() {
            tracing::debug!(folder_id = %folder_id, path = %root_path.display(), "skipping FS watcher for offline/missing folder");
            return;
        }

        let (tx, rx) = mpsc::unbounded_channel::<notify::Result<Event>>();
        let mut watcher = match RecommendedWatcher::new(
            move |res| {
                let _ = tx.send(res);
            },
            notify::Config::default(),
        ) {
            Ok(w) => w,
            Err(err) => {
                tracing::warn!(folder_id = %folder_id, error = %err, "failed to create FS watcher");
                return;
            }
        };

        if let Err(err) = watcher.watch(&root_path, RecursiveMode::Recursive) {
            tracing::warn!(
                folder_id = %folder_id,
                path = %root_path.display(),
                error = %err,
                "failed to watch folder directory"
            );
            return;
        }

        let cancel = state.shutdown_token.child_token();
        let task_cancel = cancel.clone();
        let task_state = state.clone();
        let fid = folder_id.clone();
        let root_clone = root_path.clone();

        tokio::spawn(async move {
            run_folder_debounce_loop(task_state, fid, root_clone, rx, task_cancel).await;
        });

        self.watchers.lock().insert(
            folder_id,
            FolderWatchEntry {
                cancel,
                _watcher: watcher,
            },
        );
    }

    /// Stops and removes the filesystem watcher for `folder_id`.
    pub fn unwatch_folder(&self, folder_id: &str) {
        if let Some(entry) = self.watchers.lock().remove(folder_id) {
            entry.cancel.cancel();
        }
    }

    /// Stops and removes all active filesystem watchers.
    pub fn stop_all(&self) {
        let mut guard = self.watchers.lock();
        for (_, entry) in guard.drain() {
            entry.cancel.cancel();
        }
    }
}

async fn run_folder_debounce_loop(
    state: Arc<AppState>,
    folder_id: String,
    root_path: PathBuf,
    mut rx: mpsc::UnboundedReceiver<notify::Result<Event>>,
    cancel: CancellationToken,
) {
    // The app's own folders (uploads, caches) inside this library are handled elsewhere: an
    // upload landing there must not be imported a second time under this folder.
    let app_dirs: Vec<PathBuf> = crate::ingest::scanner::app_owned_dirs_inside(&state, &root_path)
        .await
        .into_iter()
        .map(|rel| root_path.join(rel))
        .collect();
    let ignored = |p: &Path| {
        app_dirs.iter().any(|d| p.starts_with(d)) || should_ignore_watch_path(&root_path, p)
    };
    let mut pending_paths: HashSet<PathBuf> = HashSet::new();
    let mut needs_full_scan = false;
    let mut debounce_active = false;
    let sleep = tokio::time::sleep(WATCHER_DEBOUNCE);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe_evt = rx.recv() => {
                let Some(res) = maybe_evt else {
                    break;
                };
                match res {
                    Ok(event) => {
                        let all_ignored = !event.paths.is_empty()
                            && event
                                .paths
                                .iter()
                                .all(|p| ignored(p));
                        // Only removals/renames of photos, videos or folders can need a rescan;
                        // other apps' temporary files (catalog journals and the like) must not
                        // queue a full walk of the library each time.
                        let removal_matters = event.paths.is_empty()
                            || event.paths.iter().any(|p| !is_known_non_media_file(p));
                        let is_removal = matches!(
                            event.kind,
                            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                        );
                        if event.need_rescan()
                            || (!all_ignored && removal_matters && is_removal && event.paths.is_empty())
                        {
                            needs_full_scan = true;
                            debounce_active = true;
                            sleep.as_mut().reset(tokio::time::Instant::now() + WATCHER_DEBOUNCE);
                        } else if is_removal {
                            // Removed/renamed paths are checked one by one (a removed photo is
                            // marked missing, a renamed one relinked); only folders, or many
                            // changes at once, fall back to a full walk.
                            let mut added = false;
                            for p in event.paths {
                                if !ignored(&p) && !is_known_non_media_file(&p) {
                                    pending_paths.insert(p);
                                    added = true;
                                }
                            }
                            if added {
                                debounce_active = true;
                                sleep.as_mut().reset(tokio::time::Instant::now() + WATCHER_DEBOUNCE);
                            }
                        } else if matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Modify(_)
                        ) {
                            let mut added = false;
                            for p in event.paths {
                                if !ignored(&p) {
                                    pending_paths.insert(p);
                                    added = true;
                                }
                            }
                            if added {
                                debounce_active = true;
                                sleep.as_mut().reset(tokio::time::Instant::now() + WATCHER_DEBOUNCE);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            folder_id = %folder_id,
                            error = %err,
                            "FS watcher overflow/error; triggering incremental rescan"
                        );
                        needs_full_scan = true;
                        debounce_active = true;
                        sleep.as_mut().reset(tokio::time::Instant::now() + WATCHER_DEBOUNCE);
                    }
                }
            }
            () = &mut sleep, if debounce_active => {
                debounce_active = false;
                let do_full = needs_full_scan || pending_paths.len() > 32;
                let batch: Vec<PathBuf> = pending_paths.drain().collect();
                needs_full_scan = false;

                if do_full {
                    if let Err(err) = state.scanner.enqueue_folder_scan(&state, folder_id.clone()).await {
                        tracing::debug!(folder_id = %folder_id, error = ?err, "watcher scan enqueue skipped");
                    }
                } else if !batch.is_empty() {
                    process_debounced_paths(&state, &folder_id, batch).await;
                }
            }
        }
    }
}

async fn process_debounced_paths(state: &Arc<AppState>, folder_id: &str, paths: Vec<PathBuf>) {
    let fid = folder_id.to_string();
    let folder = match state
        .db
        .read(move |conn| repo::folders::get_folder_by_id(conn, &fid))
        .await
    {
        Ok(Some(f)) => f,
        _ => return,
    };

    // Checking paths can stall for seconds while a sleeping hard drive spins up.
    let root = PathBuf::from(&folder.root_path);
    let (files, gone, mut trigger_rescan) = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut gone = Vec::new();
        let mut rescan = false;
        for path in paths {
            if path.is_dir() {
                rescan = true;
            } else if !path.exists() {
                match rel_path_of_removed(&root, &path) {
                    Some(rel) => gone.push(rel),
                    None => rescan = true,
                }
            } else if classify_path(&path).is_some() {
                files.push(path);
            }
        }
        (files, gone, rescan)
    })
    .await
    .unwrap_or((Vec::new(), Vec::new(), true));

    // Removed paths first, so a rename's new path below is relinked to the same photo. A drive
    // being unplugged also reports removals: never mark files missing unless it is still there.
    if !gone.is_empty()
        && !trigger_rescan
        && !matches!(
            crate::ingest::scanner::verify_volume_online(state, &folder).await,
            Ok(true)
        )
    {
        return;
    }
    if !gone.is_empty() && !trigger_rescan {
        let fid = folder.id.clone();
        let now_ms = chrono::Utc::now().timestamp_millis();
        match state
            .db
            .write(move |conn| {
                let mut missing = Vec::new();
                let mut is_dir = false;
                for rel in &gone {
                    match repo::ingest::get_folder_file_by_rel_path(conn, &fid, rel)? {
                        Some(entry) if !entry.is_missing => missing.push(entry.file_id),
                        Some(_) => {}
                        // Not a recorded file: a removed folder needs a walk; anything else
                        // (temporary files, photos the app itself just deleted) needs nothing.
                        None => is_dir |= repo::ingest::folder_has_files_under(conn, &fid, rel)?,
                    }
                }
                if !is_dir {
                    repo::ingest::mark_files_missing(conn, &missing, now_ms)?;
                }
                Ok((is_dir, !missing.is_empty()))
            })
            .await
        {
            Ok((true, _)) => trigger_rescan = true,
            Ok((false, true)) => {
                let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
                    folder_id: folder.id.clone(),
                    action: "scanned".to_string(),
                });
                // Unless the file comes back (or is moved into another library folder) within
                // the grace period, its photo is removed then.
                crate::ingest::scanner::schedule_missing_purge(state, folder.id.clone());
            }
            Ok((false, false)) => {}
            Err(err) => {
                tracing::warn!(folder_id = %folder.id, error = %err, "marking removed files failed");
                trigger_rescan = true;
            }
        }
    }

    for path in files {
        if let Err(err) = ingest_single_file(state, &folder, &path).await {
            tracing::warn!(
                folder_id = %folder.id,
                path = %path.display(),
                error = %err,
                "targeted watcher ingest failed"
            );
        }
    }

    if trigger_rescan {
        let _ = state.scanner.enqueue_folder_scan(state, folder.id).await;
    }
}

/// Library-relative path (`/`-separated) of a path that no longer exists, or `None` when it can't
/// be placed under `root` (or is `root` itself).
fn rel_path_of_removed(root: &Path, path: &Path) -> Option<String> {
    let rel = match path.strip_prefix(root) {
        Ok(r) => r.to_path_buf(),
        // Event paths may be canonical (e.g. /private/var on macOS) while the root is not.
        Err(_) => path
            .strip_prefix(std::fs::canonicalize(root).ok()?)
            .ok()?
            .to_path_buf(),
    };
    let parts: Vec<String> = rel
        .components()
        .map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Files other apps create and delete all the time (databases, journals, locks, logs, temp
/// files). Removing one can't need a rescan; anything else might be a photo, a video or a
/// folder (folder names often contain dots, like "2019.06.15 Birthday").
fn is_known_non_media_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "tmp"
            | "temp"
            | "db"
            | "db-journal"
            | "db-wal"
            | "db-shm"
            | "sqlite"
            | "sqlite-journal"
            | "sqlite-wal"
            | "sqlite-shm"
            | "wal"
            | "shm"
            | "journal"
            | "lock"
            | "lck"
            | "log"
            | "part"
            | "crdownload"
            | "partial"
            | "download"
            | "ini"
            | "lrcat-journal"
            | "lrcat-wal"
            | "lrcat-shm"
            | "plist"
            | "ds_store"
            | "bak"
            | "swp"
    )
}

fn should_ignore_watch_path(root: &Path, path: &Path) -> bool {
    let rel_owned: std::path::PathBuf;
    let rel = if let Ok(r) = path.strip_prefix(root) {
        r
    } else if let (Ok(cr), Ok(cp)) = (std::fs::canonicalize(root), std::fs::canonicalize(path)) {
        if let Ok(r) = cp.strip_prefix(&cr) {
            rel_owned = r.to_path_buf();
            rel_owned.as_path()
        } else {
            return false;
        }
    } else {
        // When `path` was just deleted, `canonicalize` fails; inspect ONLY the basename so
        // hidden ancestor directories outside `root` (e.g. `~/.config/...`) never suppress rescans.
        return path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_ignored_entry);
    };
    for comp in rel.components() {
        if let std::path::Component::Normal(s) = comp {
            if let Some(name) = s.to_str() {
                if is_ignored_entry(name) || truongphoto_media::classify::is_other_app_library(name)
                {
                    return true;
                }
            }
        }
    }
    false
}
