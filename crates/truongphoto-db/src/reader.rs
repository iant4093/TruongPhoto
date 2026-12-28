use crate::error::{DbError, DbResult};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::Semaphore;

const READ_PRAGMAS: &str = "
    PRAGMA query_only = ON;
    PRAGMA busy_timeout = 5000;
    PRAGMA foreign_keys = ON;
    PRAGMA temp_store = MEMORY;
    PRAGMA cache_size = -16000;
    PRAGMA mmap_size = 1073741824;
";

/// Install one callback per connection. The callback can only observe the
/// caller currently borrowing this connection, never a later user of it.
struct Reader {
    db: Connection,
    current: Arc<Mutex<Option<Weak<()>>>>,
}

struct Readers {
    path: PathBuf,
    conns: Mutex<Vec<Reader>>,
    capacity: u32,
    closed: Arc<AtomicBool>,
}

impl Readers {
    fn open_reader(&self) -> DbResult<Reader> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut db = Connection::open_with_flags(&self.path, flags)?;
        db.execute_batch(READ_PRAGMAS)?;
        let current = Arc::new(Mutex::new(None::<Weak<()>>));
        let running = current.clone();
        let closed = self.closed.clone();
        // Skip callbacks on small lookups. Dropped HTTP requests and app
        // shutdown both interrupt long reads, including SQL sorts.
        db.progress_handler(
            16_384,
            Some(move || {
                closed.load(Ordering::Acquire)
                    || running
                        .lock()
                        .as_ref()
                        .is_some_and(|request| request.strong_count() == 0)
            }),
        )?;
        Ok(Reader { db, current })
    }
}

/// Bounded read-only SQLite WAL connection pool.
#[derive(Clone)]
pub struct ReadPool {
    sem: Arc<Semaphore>,
    readers: Arc<Readers>,
}

impl ReadPool {
    /// Opens `pool_size` read-only SQLite connections configured with `PRAGMA query_only = ON`.
    pub fn open(db_path: &Path, pool_size: usize) -> DbResult<Self> {
        let pool_size = pool_size.max(1);
        let capacity = u32::try_from(pool_size)
            .map_err(|_| DbError::InvalidArgument("read pool too large".into()))?;
        let readers = Readers {
            path: db_path.to_path_buf(),
            capacity,
            conns: Mutex::new(Vec::with_capacity(pool_size)),
            closed: Arc::new(AtomicBool::new(false)),
        };
        for _ in 0..pool_size {
            let reader = readers.open_reader()?;
            readers.conns.lock().push(reader);
        }
        Ok(Self {
            sem: Arc::new(Semaphore::new(pool_size)),
            readers: Arc::new(readers),
        })
    }

    /// Stop new work and release read snapshots before the writer checkpoints the WAL.
    pub async fn close(&self) {
        self.readers.closed.store(true, Ordering::Release);
        // Each worker holds its permit until after dropping the connection.
        // Wait for that handoff before closing the semaphore. Bound the wait
        // in case a closure is blocked outside SQLite and cannot be interrupted.
        let drained = tokio::time::timeout(
            Duration::from_secs(2),
            self.sem.acquire_many(self.readers.capacity),
        )
        .await;
        self.sem.close();
        if drained.is_err() {
            tracing::warn!("timed out draining active database readers");
        }
        let conns = std::mem::take(&mut *self.readers.conns.lock());
        let _ = tokio::task::spawn_blocking(move || drop(conns)).await;
    }

    /// Executes a blocking read closure against a pooled read-only connection.
    pub async fn read<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        if self.readers.closed.load(Ordering::Acquire) {
            return Err(DbError::SemaphoreClosed);
        }
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DbError::SemaphoreClosed)?;
        // Requests queued before close may get a permit while it is draining.
        if self.readers.closed.load(Ordering::Acquire) {
            return Err(DbError::SemaphoreClosed);
        }
        let readers = self.readers.clone();

        // spawn_blocking keeps running if its future is dropped. Only this
        // async caller holds the strong reference. Writers are independent.
        let request = Arc::new(());
        let waiting = Arc::downgrade(&request);
        let result = tokio::task::spawn_blocking(move || {
            // Keep `_permit` before `guard` so `guard` always drops and returns the
            // connection to `conns` before `_permit` releases the semaphore slot.
            let _permit = permit;
            if readers.closed.load(Ordering::Acquire) || waiting.strong_count() == 0 {
                return Err(DbError::SemaphoreClosed);
            }
            // An earlier failed rollback discards its connection. Refill
            // that slot on demand, with the same read-only settings.
            let idle = readers.conns.lock().pop();
            let conn = match idle {
                Some(conn) => conn,
                None if readers.closed.load(Ordering::Acquire) => {
                    return Err(DbError::SemaphoreClosed)
                }
                None => readers.open_reader()?,
            };
            *conn.current.lock() = Some(waiting);
            let guard = ConnGuard {
                conn: Some(conn),
                pool: readers,
            };
            let res = f(guard.conn_ref());
            drop(guard);
            res
        })
        .await;
        drop(request);
        result.map_err(|e| DbError::TaskJoin(e.to_string()))?
    }
}

struct ConnGuard {
    conn: Option<Reader>,
    pool: Arc<Readers>,
}

impl ConnGuard {
    fn conn_ref(&self) -> &Connection {
        &self
            .conn
            .as_ref()
            .expect("ConnGuard connection present before Drop")
            .db
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            *conn.current.lock() = None;
            // A raw BEGIN left open on cancellation or panic would otherwise
            // pin the old WAL snapshot for the next borrower.
            if !conn.db.is_autocommit() {
                if let Err(err) = conn.db.execute_batch("ROLLBACK") {
                    tracing::error!(error=%err, "could not release a read snapshot");
                    return;
                }
            }
            if !self.pool.closed.load(Ordering::Acquire) {
                let mut guard = self.pool.conns.lock();
                if !self.pool.closed.load(Ordering::Acquire) {
                    guard.push(conn);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    const LONG_QUERY: &str = "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL
            SELECT n+1 FROM numbers WHERE n<25000) SELECT sum(n) FROM numbers";

    #[tokio::test]
    async fn shutdown_interrupts_active_sql_and_releases_its_snapshot_before_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=0;
            CREATE TABLE labels (v INTEGER); INSERT INTO labels VALUES(7)",
            )
            .unwrap();
        let pool = ReadPool::open(&path, 1).unwrap();
        let (began, started) = oneshot::channel();
        let (go, resume) = std::sync::mpsc::channel();
        let (done, mut finished) = oneshot::channel();
        let borrowed = pool.clone();
        let task = tokio::spawn(async move {
            borrowed
                .read(move |conn| {
                    conn.execute_batch("BEGIN; SELECT * FROM labels")?;
                    began.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(10)).unwrap();
                    let result = conn.query_row(LONG_QUERY, [], |r| r.get::<_, i64>(0));
                    done.send(result).unwrap();
                    Ok(())
                })
                .await
        });
        started.await.unwrap();
        writer.execute("UPDATE labels SET v=8", []).unwrap();
        let checkpoint = || {
            writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(
            checkpoint(),
            1,
            "active snapshot should block the checkpoint"
        );
        let close = pool.close();
        tokio::pin!(close);
        tokio::select! {
            biased;
            _ = &mut close => panic!("closed before the active read finished"),
            _ = tokio::task::yield_now() => (),
        }
        assert!(matches!(
            pool.read(|_| Ok(())).await,
            Err(DbError::SemaphoreClosed)
        ));
        go.send(()).unwrap();
        close.await;
        let err = finished.try_recv().unwrap().unwrap_err();
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(checkpoint(), 0);
        task.await.unwrap().unwrap();
        drop(writer);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(
            reopened
                .query_row("SELECT v FROM labels", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            8
        );
    }

    #[tokio::test]
    async fn discarded_read_connection_is_replaced_on_the_next_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE TABLE labels (v INTEGER); INSERT INTO labels VALUES(7)")
            .unwrap();
        let pool = ReadPool::open(&path, 1).unwrap();
        // Simulate the slot discarded when SQLite cannot roll back a snapshot.
        pool.readers.conns.lock().clear();
        pool.read(|conn| {
            assert_eq!(
                conn.query_row("PRAGMA query_only", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                conn.query_row("SELECT v FROM labels", [], |r| r.get::<_, i64>(0))?,
                7
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(pool.readers.conns.lock().len(), 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn dropping_a_read_stops_its_sql_but_not_the_next_borrower() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE labels (v INTEGER); INSERT INTO labels VALUES(7)").unwrap();
        let pool = ReadPool::open(&path, 1).unwrap();
        let (began, started) = oneshot::channel();
        let (go, resume) = std::sync::mpsc::channel();
        let (done, finished) = oneshot::channel();
        let borrowed = pool.clone();
        let task = tokio::spawn(async move {
            borrowed
                .read(move |conn| {
                    conn.execute_batch("BEGIN; SELECT * FROM labels")?;
                    began.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(10)).unwrap();
                    let result = conn.query_row(LONG_QUERY, [], |r| r.get::<_, i64>(0));
                    done.send(result).unwrap();
                    Ok(())
                })
                .await
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        writer.execute("UPDATE labels SET v=8", []).unwrap();
        go.send(()).unwrap();
        let err = finished.await.unwrap().unwrap_err();
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        pool.read(|conn| {
            assert!(conn.is_autocommit());
            assert_eq!(
                conn.query_row("SELECT v FROM labels", [], |r| r.get::<_, i64>(0))?,
                8
            );
            assert_eq!(
                conn.query_row(LONG_QUERY, [], |r| r.get::<_, i64>(0))?,
                312_512_500
            );
            Ok(())
        })
        .await
        .unwrap();
        pool.close().await;
    }
}
