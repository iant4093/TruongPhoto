//! SQLite WAL + FTS5 persistence, single-writer actor, RO read pool,
//! rolling `VACUUM INTO` backups, and RBAC-scoped repositories for TruongPhoto.

pub mod backup;
pub mod error;
pub mod library;
pub mod migrations;
pub mod rbac_sql;
pub mod reader;
pub mod repo;
pub mod writer;

use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use backup::BackupResult;
pub use error::{DbError, DbResult};
pub use library::{open_library, OpenedLibrary};
pub use reader::ReadPool;
pub use rusqlite;
pub use writer::DbWriter;

const WRITER_PRAGMAS: &str = "
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = NORMAL;
    PRAGMA foreign_keys = ON;
    PRAGMA busy_timeout = 5000;
    PRAGMA temp_store = MEMORY;
    PRAGMA cache_size = -64000;
    PRAGMA mmap_size = 1073741824;
    PRAGMA journal_size_limit = 67108864;
";

/// Cloneable handle to TruongPhoto's SQLite persistence layer.
///
/// Owns a single dedicated OS writer thread (`tp-db-writer`) and a bounded
/// read-only connection pool (`ReadPool`) configured with `PRAGMA query_only = ON`.
#[derive(Clone)]
pub struct DbHandle {
    db_path: Arc<PathBuf>,
    writer: DbWriter,
    reader: ReadPool,
    /// Library content changes including those that affect the timeline.
    write_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Bumped by AI results ([`DbHandle::write_batched_ai`]) instead of `write_generation`.
    ai_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Thumbnail generation affects tile metadata, never which face belongs to which person.
    thumbnail_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Derived values such as sharpness that do not affect either grid.
    analysis_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Private conversations change backup contents without changing photo lists.
    chat_generation: Arc<std::sync::atomic::AtomicU64>,
}

impl DbHandle {
    /// Opens (or creates) the SQLite database at `path`, applies WAL pragmas,
    /// runs idempotent migrations, spawns `tp-db-writer`, and initializes `ReadPool`.
    pub fn open(path: impl AsRef<Path>) -> DbResult<Self> {
        let db_path = path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let rw_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut rw_conn = Connection::open_with_flags(&db_path, rw_flags)?;
        rw_conn.execute_batch(WRITER_PRAGMAS)?;
        migrations::run_migrations(&mut rw_conn)?;

        let writer = DbWriter::spawn(rw_conn)?;
        let pool_size = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 8);
        let reader = ReadPool::open(&db_path, pool_size)?;

        Ok(Self {
            db_path: Arc::new(db_path),
            writer,
            reader,
            write_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ai_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            thumbnail_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            analysis_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            chat_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Changes on library writes. AI results and conversations keep timeline caches valid.
    pub fn write_generation(&self) -> u64 {
        use std::sync::atomic::Ordering::Acquire;
        self.write_generation
            .load(Acquire)
            .wrapping_add(self.thumbnail_generation.load(Acquire))
    }

    /// Person timelines include both face assignments and tile metadata.
    pub fn layout_generation(&self, person: bool) -> u64 {
        let tiles = self.write_generation();
        if person {
            tiles.wrapping_add(
                self.ai_generation
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        } else {
            tiles
        }
    }

    /// Profiles, face assignments, burst metadata, visibility and library edits affect
    /// the People order. Preparing an existing thumbnail's colour or sharpness does not.
    pub fn people_generation(&self) -> u64 {
        use std::sync::atomic::Ordering::Acquire;
        self.write_generation
            .load(Acquire)
            .wrapping_add(self.ai_generation.load(Acquire))
    }

    /// Trip covers and highlight rankings include background sharpness updates.
    /// Face assignments and conversation history cannot change those choices.
    pub fn memory_generation(&self) -> u64 {
        self.write_generation().wrapping_add(
            self.analysis_generation
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Only for thumbnail paths, ready flags and statistics on existing photos.
    /// Still invalidates the timeline, insight data, and backup snapshots.
    pub async fn write_thumbnails<F>(&self, f: F) -> DbResult<()>
    where
        F: FnOnce(&mut Connection) -> DbResult<()> + Send + 'static,
    {
        self.writer
            .write_tracked(f, Some(self.thumbnail_generation.clone()))
            .await
    }

    /// Returns the filesystem path to the primary SQLite database file.
    pub fn db_path(&self) -> &Path {
        self.db_path.as_path()
    }

    /// Returns the current on-disk size in bytes of the primary DB file (plus any active `-wal`).
    pub fn db_size_bytes(&self) -> u64 {
        let main_len = std::fs::metadata(self.db_path.as_ref())
            .map(|m| m.len())
            .unwrap_or(0);
        let mut wal_path = self.db_path.as_os_str().to_owned();
        wal_path.push("-wal");
        let wal_len = std::fs::metadata(wal_path).map(|m| m.len()).unwrap_or(0);
        main_len.saturating_add(wal_len)
    }

    /// Changes whenever library content changes, AI results included. Use for results that depend on
    /// faces, tags or embeddings (people, duplicates, year in review).
    pub fn any_generation(&self) -> u64 {
        use std::sync::atomic::Ordering::Acquire;
        self.write_generation()
            .wrapping_add(self.ai_generation.load(Acquire))
            .wrapping_add(self.analysis_generation.load(Acquire))
    }

    /// [`DbHandle::write_batched`] for AI results (embeddings, faces, tags, text): they don't
    /// change the timeline, so they only invalidate results keyed on [`any_generation`] —
    /// otherwise weeks of indexing would make every phone re-download the timeline index.
    ///
    /// [`any_generation`]: DbHandle::any_generation
    pub async fn write_batched_ai<F>(&self, f: F) -> DbResult<()>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> DbResult<()> + Send + 'static,
    {
        self.writer
            .write_batched_tracked(f, Some(self.ai_generation.clone()))
            .await
    }

    /// Analysis that changes neither the timeline nor People (sharpness,
    /// staging embeddings or stage flags). Insight reports and backups stay current.
    pub async fn write_batched_analysis<F>(&self, f: F) -> DbResult<()>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> DbResult<()> + Send + 'static,
    {
        self.writer
            .write_batched_tracked(f, Some(self.analysis_generation.clone()))
            .await
    }

    /// Executes an immediate isolated write closure on the single-writer thread.
    pub async fn write<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> DbResult<T> + Send + 'static,
    {
        self.writer
            .write_tracked(f, Some(self.write_generation.clone()))
            .await
    }

    /// Conversation records are backed up but never used to build library caches.
    pub async fn write_chat<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> DbResult<T> + Send + 'static,
    {
        self.writer
            .write_tracked(f, Some(self.chat_generation.clone()))
            .await
    }

    pub fn backup_generation(&self) -> u64 {
        self.any_generation().wrapping_add(
            self.chat_generation
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Like [`DbHandle::write`] for bookkeeping that never changes library content (cache
    /// accounting), so it does not invalidate results cached against [`write_generation`].
    ///
    /// [`write_generation`]: DbHandle::write_generation
    pub async fn write_bookkeeping<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> DbResult<T> + Send + 'static,
    {
        self.writer.write(f).await
    }

    /// Submits a write closure to be coalesced into a shared `BEGIN IMMEDIATE` transaction
    /// with per-item `SAVEPOINT` isolation.
    pub async fn write_batched<F>(&self, f: F) -> DbResult<()>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> DbResult<()> + Send + 'static,
    {
        self.writer
            .write_batched_tracked(f, Some(self.write_generation.clone()))
            .await
    }

    /// Executes a read-only closure on a pooled `PRAGMA query_only = ON` connection.
    pub async fn read<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        self.reader.read(f).await
    }

    /// Creates a consistent snapshot backup via `VACUUM INTO` in `backup_dir`
    /// and prunes older `library-*.db` snapshots beyond `keep_count`.
    pub async fn backup_to_dir(
        &self,
        backup_dir: impl AsRef<Path>,
        keep_count: usize,
    ) -> DbResult<BackupResult> {
        backup::backup_to_dir(
            self.db_path.as_ref().clone(),
            backup_dir.as_ref().to_path_buf(),
            keep_count,
        )
        .await
    }

    /// Drains read connections, checkpoints WAL (`TRUNCATE`), and cleanly shuts down the writer thread.
    pub async fn shutdown(&self) -> DbResult<()> {
        self.reader.close().await;
        self.writer.shutdown().await
    }
}
