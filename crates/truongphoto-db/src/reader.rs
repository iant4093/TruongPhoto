use crate::error::{DbError, DbResult};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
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

/// Bounded read-only SQLite WAL connection pool.
#[derive(Clone)]
pub struct ReadPool {
    sem: Arc<Semaphore>,
    conns: Arc<Mutex<Vec<Reader>>>,
    closed: Arc<AtomicBool>,
}

impl ReadPool {
    /// Opens `pool_size` read-only SQLite connections configured with `PRAGMA query_only = ON`.
    pub fn open(db_path: &Path, pool_size: usize) -> DbResult<Self> {
        let pool_size = pool_size.max(1);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conns = Vec::with_capacity(pool_size);

        for _ in 0..pool_size {
            let mut db = Connection::open_with_flags(db_path, flags)?;
            db.execute_batch(READ_PRAGMAS)?;
            let current = Arc::new(Mutex::new(None::<Weak<()>>));
            let running = current.clone();
            // Skip callbacks on small lookups. Dropping an HTTP request or
            // timing out a search interrupts long reads, including SQL sorts.
            db.progress_handler(
                16_384,
                Some(move || {
                    running
                        .lock()
                        .as_ref()
                        .is_some_and(|request| request.strong_count() == 0)
                }),
            )?;
            conns.push(Reader { db, current });
        }

        Ok(Self {
            sem: Arc::new(Semaphore::new(pool_size)),
            conns: Arc::new(Mutex::new(conns)),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Closes the read pool and drops all pooled SQLite read connections so WAL checkpoints
    /// (`PRAGMA wal_checkpoint(TRUNCATE)`) are not blocked by lingering readers.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.sem.close();
        let conns = std::mem::take(&mut *self.conns.lock());
        let _ = tokio::task::spawn_blocking(move || drop(conns)).await;
    }

    /// Executes a blocking read closure against a pooled read-only connection.
    pub async fn read<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DbResult<T> + Send + 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(DbError::SemaphoreClosed);
        }
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DbError::SemaphoreClosed)?;
        let conns = self.conns.clone();
        let closed = self.closed.clone();

        // spawn_blocking keeps running if its future is dropped. Only this
        // async caller holds the strong reference. Writers are independent.
        let request = Arc::new(());
        let waiting = Arc::downgrade(&request);
        let result = tokio::task::spawn_blocking(move || {
            // Keep `_permit` before `guard` so `guard` always drops and returns the
            // connection to `conns` before `_permit` releases the semaphore slot.
            let _permit = permit;
            if closed.load(Ordering::Acquire) || waiting.strong_count() == 0 {
                return Err(DbError::SemaphoreClosed);
            }
            let conn = conns
                .lock()
                .pop()
                .ok_or_else(|| DbError::TaskJoin("read pool connection missing".to_string()))?;
            *conn.current.lock() = Some(waiting);
            let guard = ConnGuard {
                conn: Some(conn),
                pool: conns,
                closed,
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
    pool: Arc<Mutex<Vec<Reader>>>,
    closed: Arc<AtomicBool>,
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
            if !self.closed.load(Ordering::Acquire) {
                let mut guard = self.pool.lock();
                if !self.closed.load(Ordering::Acquire) {
                    guard.push(conn);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;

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
        const LONG_QUERY: &str = "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL
            SELECT n+1 FROM numbers WHERE n<25000) SELECT sum(n) FROM numbers";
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
