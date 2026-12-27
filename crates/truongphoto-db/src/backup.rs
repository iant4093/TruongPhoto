use crate::error::{DbError, DbResult};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Result metadata returned by a rolling `VACUUM INTO` snapshot backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupResult {
    pub path: PathBuf,
    #[serde(default)]
    pub includes_vectors: bool,
    pub size_bytes: u64,
    pub created_at_ms: i64,
    pub pruned_files: usize,
}

/// Runs a consistent WAL snapshot backup via `VACUUM INTO` and prunes older snapshots.
pub async fn backup_to_dir(
    db_path: PathBuf,
    backup_dir: PathBuf,
    keep_count: usize,
) -> DbResult<BackupResult> {
    tokio::task::spawn_blocking(move || backup_blocking(&db_path, &backup_dir, keep_count, None))
        .await
        .map_err(|e| DbError::TaskJoin(e.to_string()))?
}

pub fn backup_blocking(
    db_path: &Path,
    backup_dir: &Path,
    keep_count: usize,
    vectors: Option<&Path>,
) -> DbResult<BackupResult> {
    std::fs::create_dir_all(backup_dir)?;

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;

    let (now, final_path, tmp_path) = loop {
        let now = Utc::now();
        let stamp = now.format("%Y%m%d-%H%M%S-%3f").to_string();
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let final_name = format!("library-{stamp}.db");
        let tmp_name = format!(".library-{stamp}-{}.db.tmp", &unique[..8]);
        let final_path = backup_dir.join(final_name);
        let tmp_path = backup_dir.join(tmp_name);
        if !final_path.exists()
            && !final_path.with_extension("vectors").exists()
            && !tmp_path.exists()
        {
            break (now, final_path, tmp_path);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };

    let tmp_str = tmp_path.to_str().ok_or_else(|| {
        DbError::Backup(format!(
            "backup temp path is not valid UTF-8: {}",
            tmp_path.display()
        ))
    })?;

    if let Err(err) = conn.execute("VACUUM INTO ?1", [tmp_str]) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(DbError::Sqlite(err));
    }

    let meta = match std::fs::metadata(&tmp_path) {
        Ok(m) if m.len() > 0 => m,
        Ok(_) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(DbError::Backup(
                "VACUUM INTO produced an empty backup file".to_string(),
            ));
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(DbError::Io(err));
        }
    };

    // Publish the database last, so an incomplete bundle is never listed or
    // allowed to displace the previous good snapshot.
    let companion = final_path.with_extension("vectors");
    let extra = if let Some(source) = vectors {
        let stage = tmp_path.with_extension("vectors.tmp");
        let result = copy_vectors(&tmp_path, source, &stage).and_then(|size| {
            std::fs::rename(&stage, &companion)?;
            Ok(size)
        });
        match result {
            Ok(n) => n,
            Err(err) => {
                discard_companion(&stage);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    } else {
        0
    };

    if let Err(err) = truongphoto_core::process::rename_with_windows_retry(&tmp_path, &final_path) {
        if vectors.is_some() {
            discard_companion(&companion);
        }
        let _ = std::fs::remove_file(&tmp_path);
        return Err(DbError::Io(err));
    }

    let pruned_files = prune_old_backups(backup_dir, keep_count.max(1))?;

    Ok(BackupResult {
        path: final_path,
        size_bytes: meta.len().saturating_add(extra),
        includes_vectors: vectors.is_some(),
        created_at_ms: now.timestamp_millis(),
        pruned_files,
    })
}

/// A temporary backup file this old is not being written any more.
const STALE_TMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn is_older_than(entry: &std::fs::DirEntry, age: std::time::Duration) -> bool {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

fn prune_old_backups(backup_dir: &Path, keep_count: usize) -> DbResult<usize> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(backup_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with("library-") && name.ends_with(".db") {
                entries.push((name.to_string(), path));
            } else if name.starts_with(".library-")
                && name.ends_with(".db.tmp")
                && is_older_than(&entry, STALE_TMP_AGE)
            {
                // Left behind by a backup cut off by a crash or power loss (each is a full copy
                // of the library database).
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    // Filenames use UTC YYYYMMDD-HHMMSS-mmm, so descending lexicographical order is newest-first.
    entries.sort_by(|a, b| b.0.cmp(&a.0));

    let mut pruned = 0usize;
    for (_, path) in entries.into_iter().skip(keep_count) {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                discard_companion(&path.with_extension("vectors"));
                pruned += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(DbError::Io(e)),
        }
    }

    Ok(pruned)
}

const STORES: [&str; 4] = ["faces", "vision_tier1", "vision_tier2", "vision_tier3"];
const MARKER: &str = "truongphoto-vectors-v1";

fn copy_vectors(snapshot: &Path, source: &Path, stage: &Path) -> DbResult<u64> {
    use std::io::{Read, Seek, Write};
    std::fs::create_dir(stage)?;
    std::fs::write(stage.join(MARKER), b"1")?;
    let db = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut size = 0u64;
    for stem in STORES {
        let name = format!("{stem}.f16");
        let namespace = stem.strip_prefix("vision_").unwrap_or(stem);
        let max_slot:Option<u32>=db.query_row(if stem=="faces"{
            "SELECT MAX(vector_id) FROM (
               SELECT vector_id FROM face_embeddings WHERE NOT EXISTS
                 (SELECT 1 FROM vector_log WHERE namespace=?1 AND slot=vector_id AND payload IS NOT NULL)
               UNION ALL SELECT slot FROM previous_face_choices)"
        }else{
            "SELECT MAX(vector_id) FROM vision_embeddings WHERE model_tier=?1 AND NOT EXISTS
             (SELECT 1 FROM vector_log WHERE namespace=?1 AND slot=vector_id AND payload IS NOT NULL)"
        },[namespace],|r|r.get(0))?;
        let Some(slot) = max_slot else { continue };
        let input = source.join(&name);
        if !std::fs::symlink_metadata(&input)?.is_file() {
            return Err(DbError::Backup(format!("Invalid vector store {name}")));
        }
        let mut from = std::fs::File::open(input)?;
        let mut header = [0_u8; 32];
        from.read_exact(&mut header)?;
        let dim = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let count = u64::from_le_bytes(header[16..24].try_into().unwrap());
        let expected_dim = if stem == "faces" {
            512
        } else {
            namespace
                .parse::<truongphoto_core::AiTier>()
                .map_err(|_| DbError::Backup("Unknown vector store".into()))?
                .dim()
        };
        if &header[..8] != b"TPVEC16\0"
            || count <= u64::from(slot)
            || dim as usize != expected_dim
            || count > u64::from(u32::MAX) + 1
        {
            return Err(DbError::Backup(format!(
                "Invalid or incomplete vector store {name}"
            )));
        }
        // Flat stores are preallocated in chunks. Copy only their used prefix.
        let bytes = 32 + count * u64::from(dim) * 2;
        from.rewind()?;
        let mut out = std::fs::File::create_new(stage.join(name))?;
        if std::io::copy(&mut from.take(bytes), &mut out)? != bytes {
            return Err(DbError::Backup(
                "Vector file truncated during backup".into(),
            ));
        }
        out.flush()?;
        out.sync_all()?;
        size += bytes;
        let tombstones = format!("{stem}.tombstones.roar");
        let path = source.join(&tombstones);
        if path.try_exists()? && std::fs::symlink_metadata(&path)?.is_file() {
            size += std::fs::copy(path, stage.join(tombstones))?;
        }
    }
    Ok(size)
}

pub fn companion_size(snapshot: &Path) -> Option<u64> {
    let folder = snapshot.with_extension("vectors");
    if !std::fs::symlink_metadata(&folder).ok()?.is_dir() || !folder.join(MARKER).is_file() {
        return None;
    }
    let mut size = 0;
    for stem in STORES {
        for suffix in ["f16", "tombstones.roar"] {
            if let Ok(m) = std::fs::symlink_metadata(folder.join(format!("{stem}.{suffix}"))) {
                if m.is_file() {
                    size += m.len();
                }
            }
        }
    }
    Some(size)
}

fn discard_companion(folder: &Path) {
    if !std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir())
        || !folder.join(MARKER).is_file()
    {
        return;
    }
    for stem in STORES {
        for suffix in ["f16", "tombstones.roar"] {
            let _ = std::fs::remove_file(folder.join(format!("{stem}.{suffix}")));
        }
    }
    let _ = std::fs::remove_file(folder.join(MARKER));
    let _ = std::fs::remove_dir(folder);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paired_backups_prune_together_and_keep_last_good_copy_on_error() -> DbResult<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("test.db");
        let dest = root.path().join("snapshots");
        let mut db = Connection::open(&path)?;
        crate::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO folders(id,name,root_path,created_at_ms,updated_at_ms) VALUES('f','F','/f',1,1);
          INSERT INTO assets(id,folder_id,kind,capture_at_ms,created_at_ms,updated_at_ms) VALUES('a','f','photo',1,1,1);
          INSERT INTO vision_embeddings VALUES('tier1',0,'a',0,1)")?;
        drop(db);
        let file = root.path().join("vision_tier1.f16");
        let dim = truongphoto_core::AiTier::Tier1.dim();
        let used = 32 + 2 * dim;
        let mut bytes = vec![0; used + 1024];
        bytes[..8].copy_from_slice(b"TPVEC16\0");
        bytes[8..12].copy_from_slice(&(dim as u32).to_le_bytes());
        bytes[16] = 1;
        bytes[32..36].copy_from_slice(&[1, 2, 3, 4]);
        std::fs::write(&file, &bytes)?;
        let first = backup_blocking(&path, &dest, 1, Some(root.path()))?;
        assert_eq!(companion_size(&first.path), Some(used as u64));
        let paired = first.path.with_extension("vectors");
        assert_eq!(
            std::fs::read(paired.join("vision_tier1.f16"))?,
            bytes[..used]
        );
        std::fs::write(&file, b"broken")?;
        assert!(backup_blocking(&path, &dest, 1, Some(root.path())).is_err());
        assert!(first.path.exists() && paired.exists());
        let second = backup_blocking(&path, &dest, 1, None)?;
        assert!(second.path.exists() && !first.path.exists() && !paired.exists());
        Ok(())
    }

    #[test]
    fn prune_removes_only_stale_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir
            .path()
            .join(".library-20200101-000000-000-abcd1234.db.tmp");
        let fresh = dir
            .path()
            .join(".library-20200101-000001-000-abcd1234.db.tmp");
        let backup = dir.path().join("library-20200101-000000-000.db");
        for p in [&stale, &fresh, &backup] {
            std::fs::write(p, b"x").unwrap();
        }
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();

        let pruned = prune_old_backups(dir.path(), 5).unwrap();
        assert_eq!(pruned, 0);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(backup.exists());
    }
}
