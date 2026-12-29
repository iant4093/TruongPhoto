use crate::ingest::scanner::{ingest_single_file, IngestOrigin};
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
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use truongphoto_core::RbacScope;
use truongphoto_core::WsServerEvent;
use truongphoto_db::repo;
use truongphoto_media::classify::{classify_path, is_ignored_entry};

const WATCHER_DEBOUNCE: Duration = Duration::from_millis(500);

// Backpressure cannot pause an OS watcher. Bound both the notification
// backlog and the distinct paths held during a busy copy. Once a batch no
// longer fits, one incremental directory scan covers the whole batch.
const MAX_QUEUED_EVENTS: usize = 128;
const TARGETED_PATHS: usize = 32;
const MAX_DEBOUNCE: Duration = Duration::from_secs(15);

struct EventQueue {
    tx: mpsc::Sender<notify::Result<Event>>,
    overflow: Arc<Notify>,
}
impl EventQueue {
    fn push(&self, event: notify::Result<Event>) {
        if let Ok(e) = &event {
            if e.need_rescan() {
                self.overflow.notify_one();
                return;
            }
            if !matches!(
                e.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            ) {
                return;
            }
            if e.paths.len() > TARGETED_PATHS {
                self.overflow.notify_one();
                return;
            }
        }
        if matches!(
            self.tx.try_send(event),
            Err(mpsc::error::TrySendError::Full(_))
        ) {
            // Notify keeps a single permit even while the consumer is
            // blocked in file I/O. No extra tasks or path lists accumulate.
            self.overflow.notify_one();
        }
    }
}

#[derive(Default)]
struct Batch {
    paths: HashSet<PathBuf>,
    full_scan: bool,
    first: Option<Instant>,
}
impl Batch {
    fn rescan(&mut self) {
        self.paths.clear();
        self.full_scan = true;
    }

    fn add(&mut self, event: Event, ignored: impl Fn(&Path) -> bool) -> bool {
        let removal = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        if removal && event.paths.is_empty() {
            self.rescan();
            return true;
        }
        let mut changed = false;
        for path in event.paths {
            if ignored(&path) || (removal && is_known_non_media_file(&path)) {
                continue;
            }
            if self.full_scan {
                return true;
            }
            self.paths.insert(path);
            changed = true;
            if self.paths.len() > TARGETED_PATHS {
                self.rescan();
                break;
            }
        }
        changed
    }

    fn deadline(&mut self, now: Instant) -> Instant {
        // Continual notifications should not defer every import indefinitely.
        let started = *self.first.get_or_insert(now);
        (now + WATCHER_DEBOUNCE).min(started + MAX_DEBOUNCE)
    }
}

struct FolderWatchEntry {
    cancel: CancellationToken,
    watcher: Option<RecommendedWatcher>,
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

        // One sleeping or disconnected drive should not delay all the others.
        use futures_util::StreamExt;
        futures_util::stream::iter(folders)
            .for_each_concurrent(3, |folder| async move {
                if !folder.is_offline && !state.shutdown_token.is_cancelled() {
                    self.ensure_watched(state, folder.id, PathBuf::from(folder.root_path))
                        .await;
                }
            })
            .await;
    }

    /// Reserve before doing any I/O. Removing the folder cancels even a
    /// registration still waiting for a drive to wake up. If the caller
    /// goes away, a later ensure can replace the cancelled reservation.
    pub async fn ensure_watched(
        &self,
        state: &Arc<AppState>,
        folder_id: String,
        root_path: PathBuf,
    ) {
        let cancel = state.shutdown_token.child_token();
        let guard = cancel.clone().drop_guard();
        {
            let mut entries = self.watchers.lock();
            if entries
                .get(&folder_id)
                .is_some_and(|entry| !entry.cancel.is_cancelled())
            {
                return;
            }
            entries.insert(
                folder_id.clone(),
                FolderWatchEntry {
                    cancel: cancel.clone(),
                    watcher: None,
                },
            );
        }

        let (tx, rx) = mpsc::channel(MAX_QUEUED_EVENTS);
        let overflow = Arc::new(Notify::new());
        let queue = EventQueue {
            tx,
            overflow: overflow.clone(),
        };
        let registration = register(state, &folder_id, root_path.clone(), queue, &cancel).await;
        let mut entries = self.watchers.lock();
        if cancel.is_cancelled() {
            return;
        }
        let watcher = match registration {
            Ok(Some(watcher)) => watcher,
            result => {
                if let Err(error) = result {
                    tracing::warn!(%folder_id,%error,"failed to register filesystem watcher");
                }
                entries.remove(&folder_id);
                return;
            }
        };
        let Some(entry) = entries.get_mut(&folder_id) else {
            return;
        };
        entry.watcher = Some(watcher);
        let cancel = guard.disarm();
        spawn_debounce_loop(state.clone(), folder_id, root_path, rx, overflow, cancel);
    }

    /// Stops and removes the filesystem watcher for `folder_id`.
    pub fn unwatch_folder(&self, folder_id: &str) {
        let mut entries = self.watchers.lock();
        if let Some(entry) = entries.remove(folder_id) {
            entry.cancel.cancel();
            drop(entries);
        }
    }

    /// Stops and removes all active filesystem watchers.
    pub fn stop_all(&self) {
        let mut guard = self.watchers.lock();
        let entries = std::mem::take(&mut *guard);
        for entry in entries.values() {
            entry.cancel.cancel();
        }
        drop(guard);
    }
}

fn spawn_debounce_loop(
    state: Arc<AppState>,
    folder_id: String,
    root: PathBuf,
    rx: mpsc::Receiver<notify::Result<Event>>,
    overflow: Arc<Notify>,
    cancel: CancellationToken,
) {
    tokio::spawn(run_folder_debounce_loop(
        state, folder_id, root, rx, overflow, cancel,
    ));
}

async fn register(
    state: &Arc<AppState>,
    folder_id: &str,
    root: PathBuf,
    queue: EventQueue,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<RecommendedWatcher>> {
    // Startup can race a folder removal between listing it and reserving it.
    let id = folder_id.to_owned();
    let Some(folder) = state
        .db
        .read(move |conn| repo::folders::get_folder_by_id(conn, &id))
        .await?
    else {
        return Ok(None);
    };
    if folder.is_offline || Path::new(&folder.root_path) != root || cancel.is_cancelled() {
        return Ok(None);
    }
    let app_dirs: Vec<PathBuf> = crate::ingest::scanner::app_owned_dirs_inside(state, &root)
        .await?
        .into_iter()
        .map(|rel| root.join(rel))
        .collect();
    let stop = cancel.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        if stop.is_cancelled() || !root.is_dir() {
            return Ok(None);
        }
        let mut watcher = RecommendedWatcher::new(
            move |mut result: notify::Result<Event>| {
                // Caches and nested uploads have their own records. Drop them
                // before they can fill the queue or cause a rescan loop.
                if let Ok(event) = &mut result {
                    if !event.need_rescan() && !event.paths.is_empty() {
                        event
                            .paths
                            .retain(|path| !app_dirs.iter().any(|dir| path.starts_with(dir)));
                        if event.paths.is_empty() {
                            return;
                        }
                    }
                }
                queue.push(result);
            },
            notify::Config::default(),
        )?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        Ok(Some(watcher))
    })
    .await?
}

async fn run_folder_debounce_loop(
    state: Arc<AppState>,
    folder_id: String,
    root_path: PathBuf,
    mut rx: mpsc::Receiver<notify::Result<Event>>,
    overflow: Arc<Notify>,
    cancel: CancellationToken,
) {
    let ignored = |p: &Path| should_ignore_watch_path(&root_path, p);
    let mut batch = Batch::default();
    let sleep = tokio::time::sleep(WATCHER_DEBOUNCE);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            () = &mut sleep, if batch.first.is_some() => {
                let changes=std::mem::take(&mut batch);
                if changes.full_scan {
                    if let Err(err) = state.scanner.enqueue_folder_scan(&state, folder_id.clone()).await {
                        tracing::debug!(folder_id = %folder_id, error = ?err, "watcher scan enqueue skipped");
                    }
                } else if !changes.paths.is_empty() {
                    process_debounced_paths(&state, &folder_id, changes.paths.into_iter().collect(),&cancel).await;
                }
                continue;
            }
            _ = overflow.notified() => batch.rescan(),
            result = rx.recv() => {
                match result {
                    None => break,
                    Some(Ok(event)) => {
                        if !batch.add(event,ignored){ continue; }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%folder_id, %error, "filesystem watcher will rescan");
                        batch.rescan();
                    }
                }
            }
        }
        sleep.as_mut().reset(batch.deadline(Instant::now()));
    }
}

async fn process_debounced_paths(
    state: &Arc<AppState>,
    folder_id: &str,
    paths: Vec<PathBuf>,
    cancel: &CancellationToken,
) {
    // Serialise targeted updates with full scans and folder removal.
    // A scan's snapshot must not overwrite a rename or import it twice.
    let lock = state.scanner.folder_lock(folder_id);
    let _guard = tokio::select! {
        biased;
        _=cancel.cancelled()=>return,
        guard=lock.lock()=>guard,
    };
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
            // A busy or inaccessible file is not evidence of removal.
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => rescan = true,
                Ok(meta) if meta.is_file() && classify_path(&path).is_some() => files.push(path),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match rel_path_of_removed(&root, &path) {
                        Some(rel) => gone.push(rel),
                        None => rescan = true,
                    }
                }
                Err(_) => rescan = true,
            }
        }
        (files, gone, rescan)
    })
    .await
    .unwrap_or((Vec::new(), Vec::new(), true));

    if cancel.is_cancelled() {
        return;
    }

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
    let mut changed = false;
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
                changed = true;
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
        if cancel.is_cancelled() {
            return;
        }
        match ingest_single_file(state, &folder, &path, IngestOrigin::Watcher).await {
            Ok(Some(item)) => changed |= item.changed,
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    folder_id = %folder.id,
                    path = %path.display(),
                    error = %err,
                    "targeted watcher ingest failed"
                );
                trigger_rescan = true;
            }
        }
    }

    // Announce once after all writes, including both halves of a rename.
    if changed && !cancel.is_cancelled() {
        let _ = state.ws_tx.send(WsServerEvent::FolderChanged {
            folder_id: folder.id.clone(),
            action: "scanned".into(),
        });
    }
    if trigger_rescan && !cancel.is_cancelled() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, RemoveKind};

    fn created(i: usize) -> Event {
        Event::new(EventKind::Create(CreateKind::File)).add_path(format!("photo-{i}.jpg").into())
    }

    #[tokio::test]
    async fn slow_reader_falls_back_to_a_single_rescan_without_blocking_the_watcher() {
        let (tx, mut rx) = mpsc::channel(MAX_QUEUED_EVENTS);
        let overflow = Arc::new(Notify::new());
        let queue = EventQueue {
            tx,
            overflow: overflow.clone(),
        };
        for i in 0..100_000 {
            queue.push(Ok(created(i)));
        }
        assert_eq!(rx.len(), MAX_QUEUED_EVENTS);
        assert!(futures_util::FutureExt::now_or_never(overflow.notified()).is_some());
        assert!(futures_util::FutureExt::now_or_never(overflow.notified()).is_none());
        while rx.try_recv().is_ok() {}
        queue.push(Ok(Event::new(EventKind::Access(AccessKind::Any))));
        assert!(rx.is_empty());
        queue.push(Ok(created(123)));
        assert_eq!(rx.try_recv().unwrap().unwrap().paths, created(123).paths);
    }

    #[test]
    fn coalesces_paths_and_never_holds_a_directory_sized_batch() {
        let mut batch = Batch::default();
        for _ in 0..500 {
            assert!(batch.add(created(0), |_| false));
        }
        assert_eq!(batch.paths.len(), 1);
        for i in 1..TARGETED_PATHS {
            batch.add(created(i), |_| false);
        }
        assert!(!batch.full_scan);
        for i in TARGETED_PATHS..10_000 {
            batch.add(created(i), |_| false);
            assert!(batch.paths.is_empty());
        }
        assert!(batch.full_scan);
    }

    #[test]
    fn ignored_removals_stay_quiet_and_continual_writes_have_a_deadline() {
        let mut batch = Batch::default();
        let deleted = || Event::new(EventKind::Remove(RemoveKind::Any));
        assert!(!batch.add(deleted().add_path("ignored.jpg".into()), |_| true));
        assert!(!batch.add(deleted().add_path("catalog.sqlite-wal".into()), |_| false));
        assert!(!batch.full_scan);
        assert!(batch.add(deleted(), |_| false));
        assert!(batch.full_scan);
        let start = Instant::now();
        assert_eq!(batch.deadline(start), start + WATCHER_DEBOUNCE);
        assert_eq!(
            batch.deadline(start + Duration::from_millis(100)),
            start + Duration::from_millis(600)
        );
        assert_eq!(batch.deadline(start + MAX_DEBOUNCE), start + MAX_DEBOUNCE);
    }
}
