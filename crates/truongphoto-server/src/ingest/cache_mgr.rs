use chrono::Utc;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use truongphoto_core::LruCacheEntry;
use truongphoto_db::{repo, DbHandle};

const TOUCH_THROTTLE_MS: i64 = 60_000;
/// How long a failed on-demand thumbnail is not retried. Failing decodes (unsupported RAW, video
/// without ffmpeg) can take seconds and would otherwise re-run every time the tile scrolls into
/// view, tying up decode permits and the browser's few connections to the server.
const THUMB_FAILURE_TTL: Duration = Duration::from_secs(10 * 60);
const THUMB_FAILURE_MAX_ENTRIES: usize = 50_000;

// An explicit retry can follow an automatic failure immediately. Limit
// repeated clicks on the same broken photo, including simultaneous requests.
const RETRY_COOLDOWN: Duration = Duration::from_secs(3);

struct DecodeFailure {
    at: Instant,
    manual: bool,
}

impl DecodeFailure {
    fn blocks(&self, manual: bool, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.at);
        if manual {
            self.manual && elapsed < RETRY_COOLDOWN
        } else {
            elapsed < THUMB_FAILURE_TTL
        }
    }
}

/// Manages singleflight generation locks, bounded transcode/decode concurrency, and LRU disk cache eviction for `cache_dir`.
pub struct CacheManager {
    db: DbHandle,
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    last_touched: Mutex<HashMap<String, i64>>,
    image_decode_sem: Arc<tokio::sync::Semaphore>,
    raw_demosaic_sem: Arc<tokio::sync::Semaphore>,
    hls_transcode_sem: Arc<tokio::sync::Semaphore>,
    thumb_failures: Mutex<HashMap<String, DecodeFailure>>,
}

impl CacheManager {
    pub fn new(db: DbHandle) -> Self {
        Self {
            db,
            locks: Mutex::new(HashMap::new()),
            last_touched: Mutex::new(HashMap::new()),
            image_decode_sem: Arc::new(tokio::sync::Semaphore::new(4)),
            raw_demosaic_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            hls_transcode_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            thumb_failures: Mutex::new(HashMap::new()),
        }
    }

    pub fn thumb_failed_recently(&self, key: &str) -> bool {
        self.decode_blocked(key, false)
    }

    /// Only check manual retries under the singleflight lock. A concurrent
    /// waiter will see the new cached file or the latest failed attempt.
    pub fn decode_blocked(&self, key: &str, manual: bool) -> bool {
        let mut map = self.thumb_failures.lock();
        match map.get(key) {
            Some(failure) if failure.blocks(manual, Instant::now()) => true,
            Some(_) => {
                map.remove(key);
                false
            }
            None => false,
        }
    }

    pub fn record_thumb_failure(&self, key: &str) {
        self.record_decode_failure(key, false);
    }

    pub fn record_decode_failure(&self, key: &str, manual: bool) {
        let mut map = self.thumb_failures.lock();
        if map.len() >= THUMB_FAILURE_MAX_ENTRIES {
            let now = Instant::now();
            map.retain(|_, failure| failure.blocks(false, now));
            if map.len() >= THUMB_FAILURE_MAX_ENTRIES {
                map.clear();
            }
        }
        map.insert(
            key.to_string(),
            DecodeFailure {
                at: Instant::now(),
                manual,
            },
        );
    }

    pub async fn acquire_image_decode_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.image_decode_sem.clone().acquire_owned().await.ok()
    }

    pub async fn acquire_raw_demosaic_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.raw_demosaic_sem.clone().acquire_owned().await.ok()
    }

    pub async fn acquire_hls_transcode_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.hls_transcode_sem.clone().acquire_owned().await.ok()
    }

    /// Acquires an async singleflight mutex guard for `key` to prevent duplicate concurrent work.
    pub async fn singleflight_lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self.locks.lock();
            if map.len() > 512 {
                map.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        mutex.lock_owned().await
    }

    /// Upserts an `lru_cache_entries` row and atomically evicts oldest entries down to 85% of
    /// `cache_limit_gb` if exceeded (never self-evicting the newly recorded entry).
    pub async fn record_and_evict(
        &self,
        entry: LruCacheEntry,
        cache_dir: &Path,
        cache_limit_gb: u32,
    ) -> anyhow::Result<()> {
        let key = entry.cache_key.clone();
        let now_ms = entry.last_accessed_ms;
        let limit_bytes = (u64::from(cache_limit_gb.max(1))).saturating_mul(1024 * 1024 * 1024);

        let victims = self
            .db
            .write_bookkeeping(move |conn| {
                let tx = conn.transaction()?;
                repo::cache::upsert_cache_entry(&tx, &entry)?;
                let total = repo::cache::total_cache_bytes(&tx)?;
                let popped = if total > limit_bytes {
                    let target_bytes = (limit_bytes * 85) / 100;
                    let bytes_to_free = total.saturating_sub(target_bytes);
                    if bytes_to_free > 0 {
                        repo::cache::pop_oldest_entries_to_free(
                            &tx,
                            bytes_to_free,
                            Some(&entry.cache_key),
                        )?
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                tx.commit()?;
                Ok(popped)
            })
            .await?;

        {
            let mut touched = self.last_touched.lock();
            touched.insert(key, now_ms);
            for v in &victims {
                touched.remove(&v.cache_key);
            }
        }

        if !victims.is_empty() {
            let cache_root = cache_dir.to_path_buf();
            let victim_paths: Vec<String> = victims.into_iter().map(|v| v.rel_path).collect();
            tokio::task::spawn_blocking(move || {
                for rel in victim_paths {
                    if let Some(abs) = safe_join_relative(&cache_root, &rel) {
                        remove_cache_target(&abs);
                    }
                }
            })
            .await?;
        }

        Ok(())
    }

    /// Updates `last_accessed_ms` in SQLite at most once every 60 seconds per `cache_key`.
    pub async fn touch_throttled(&self, cache_key: &str) {
        let now_ms = Utc::now().timestamp_millis();
        let should_update = {
            let mut map = self.last_touched.lock();
            if map.len() > 4_096 {
                map.retain(|_, prev| now_ms.saturating_sub(*prev) < TOUCH_THROTTLE_MS);
                if map.len() > 4_096 {
                    map.clear();
                }
            }
            match map.get(cache_key) {
                Some(&prev) if now_ms.saturating_sub(prev) < TOUCH_THROTTLE_MS => false,
                _ => {
                    map.insert(cache_key.to_string(), now_ms);
                    true
                }
            }
        };

        if should_update {
            let key = cache_key.to_string();
            let _ = self
                .db
                .write_bookkeeping(move |conn| repo::cache::touch_cache_entry(conn, &key, now_ms))
                .await;
        }
    }

    /// Forget touches for entries already removed in the asset transaction.
    pub(crate) fn forget_purged_entries(&self, entries: &[(String, String)]) {
        if !entries.is_empty() {
            let mut touched = self.last_touched.lock();
            for (key, _) in entries {
                touched.remove(key);
            }
        }
    }

    /// The scanner detaches only the superseded rows before committing the change.
    pub(crate) async fn discard_entries(
        &self,
        entries: Vec<LruCacheEntry>,
        cache_dir: &Path,
    ) -> anyhow::Result<u64> {
        if entries.is_empty() {
            return Ok(0);
        }

        {
            let mut touched = self.last_touched.lock();
            for e in &entries {
                touched.remove(&e.cache_key);
            }
        }

        let cache_root = cache_dir.to_path_buf();
        let rels: Vec<String> = entries.into_iter().map(|e| e.rel_path).collect();
        let removed = tokio::task::spawn_blocking(move || {
            let mut count = 0u64;
            for rel in rels {
                if let Some(abs) = safe_join_relative(&cache_root, &rel) {
                    if remove_cache_target(&abs) {
                        count += 1;
                    }
                }
            }
            count
        })
        .await?;

        Ok(removed)
    }
}

pub(crate) fn safe_join_relative(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    let mut out = root.to_path_buf();
    let mut saw_normal = false;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => {
                out.push(seg);
                saw_normal = true;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if !saw_normal {
        return None;
    }
    Some(out)
}

/// Joins `rel` onto `root` while rejecting any symlink traversal or escape outside `root`.
pub(crate) fn safe_join_no_symlinks(root: &Path, rel: &str) -> Option<PathBuf> {
    let joined = safe_join_relative(root, rel)?;
    let canon_root = std::fs::canonicalize(root).ok()?;
    let mut probe = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                probe.push(seg);
                match std::fs::symlink_metadata(&probe) {
                    Ok(meta) if meta.file_type().is_symlink() => return None,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(joined),
                    Err(_) => return None,
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let canon_target = std::fs::canonicalize(&joined).ok()?;
    if !canon_target.starts_with(&canon_root) {
        return None;
    }
    Some(joined)
}

fn remove_cache_target(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() {
                std::fs::remove_dir_all(path).is_ok()
            } else {
                std::fs::remove_file(path).is_ok()
            }
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_manual_retry_only_waits_after_another_failed_retry() {
        let at = Instant::now();
        let failure = DecodeFailure { at, manual: false };
        assert!(failure.blocks(false, at));
        assert!(!failure.blocks(true, at));
        let retried = DecodeFailure { at, manual: true };
        assert!(retried.blocks(false, at));
        assert!(retried.blocks(true, at));
        assert!(!retried.blocks(true, at + RETRY_COOLDOWN));
        assert!(retried.blocks(false, at + RETRY_COOLDOWN));
        assert!(!retried.blocks(false, at + THUMB_FAILURE_TTL));
    }
}
