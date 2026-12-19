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
    /// Incremented after every write; lets callers cache derived results until data changes.
    write_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Bumped by AI results ([`DbHandle::write_batched_ai`]) instead of `write_generation`.
    ai_generation: Arc<std::sync::atomic::AtomicU64>,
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
        })
    }

    /// A number that changes whenever any write has been made through this handle (all writes
    /// go through it), so results computed at one generation stay valid until it moves.
    pub fn write_generation(&self) -> u64 {
        self.write_generation
            .load(std::sync::atomic::Ordering::Acquire)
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
        let wal_path = PathBuf::from(format!("{}-wal", self.db_path.display()));
        let wal_len = std::fs::metadata(wal_path).map(|m| m.len()).unwrap_or(0);
        main_len.saturating_add(wal_len)
    }

    /// Changes whenever anything changes, AI results included: for results that depend on
    /// faces, tags or embeddings (people, duplicates, year in review).
    pub fn any_generation(&self) -> u64 {
        self.write_generation().wrapping_add(
            self.ai_generation
                .load(std::sync::atomic::Ordering::Acquire),
        )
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
        let result = self.writer.write_batched(f).await;
        self.ai_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        result
    }

    /// Executes an immediate isolated write closure on the single-writer thread.
    pub async fn write<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> DbResult<T> + Send + 'static,
    {
        // Bumped on the writer thread right after the write runs, so a caller that stops
        // waiting (for example a request cancelled when the browser tab closes) still
        // invalidates results cached against the old data.
        let generation = Arc::clone(&self.write_generation);
        self.writer
            .write(move |conn| {
                let result = f(conn);
                generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                result
            })
            .await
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
        // Bumped after the shared batch transaction has committed: bumping inside the batch
        // would let a reader cache pre-commit data under the new generation.
        let result = self.writer.write_batched(f).await;
        self.write_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        result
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
