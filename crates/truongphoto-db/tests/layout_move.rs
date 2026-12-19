//! The one-time move of a real library in the old layout to the shared one, end to end.

use rusqlite::params;
use std::path::{Path, PathBuf};
use truongphoto_core::config::{AppSettings, StoragePaths};
use truongphoto_core::models::AiModelStatus;
use truongphoto_core::process::normalize_folder_path;
use truongphoto_db::repo;
use truongphoto_db::repo::ai::AiModelRow;
use truongphoto_db::repo::folders::CreateFolder;
use truongphoto_db::{open_library, DbHandle};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("tp-layout-move-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PHOTOS: usize = 40;

/// A library as versions before 1.0 left it: everything at the top of the TruongPhoto folder,
/// settings and records holding full paths into it, and a library folder outside it.
async fn seed_old_library(root: &Path) -> String {
    let old = StoragePaths::legacy(root.to_path_buf());
    old.ensure_dirs().unwrap();
    let outside = root.parent().unwrap().join(format!(
        "{}-photos",
        root.file_name().unwrap().to_string_lossy()
    ));
    std::fs::create_dir_all(&outside).unwrap();

    for i in 0..PHOTOS {
        let rel = format!("Phone/2026/IMG_{i:03}.jpg");
        let path = old.managed_uploads_dir.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("photo {i}")).unwrap();
        let thumb = old.thumbnails_dir.join(format!("a{}/b/{i}.webp", i % 4));
        std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        std::fs::write(thumb, b"thumb").unwrap();
    }
    std::fs::create_dir_all(old.models_dir.join("siglip2-large")).unwrap();
    std::fs::write(old.models_dir.join("siglip2-large/model.onnx"), b"model").unwrap();
    std::fs::create_dir_all(&old.vectors_dir).unwrap();
    std::fs::write(old.vectors_dir.join("faces.f16"), b"vectors").unwrap();
    std::fs::write(old.cache_dir.join("note"), b"cache").unwrap();

    let db = DbHandle::open(&old.db_path).unwrap();
    let uploads_root = normalize_folder_path(&old.managed_uploads_dir.to_string_lossy());
    let outside_root = normalize_folder_path(&outside.to_string_lossy());
    let models_dir = old
        .models_dir
        .join("siglip2-large")
        .to_string_lossy()
        .into_owned();
    db.write(move |conn| {
        repo::settings::save_app_settings(conn, &AppSettings::from_paths(&old))?;
        repo::folders::create_folder(
            conn,
            &CreateFolder {
                id: "uploads".into(),
                name: "Managed Uploads".into(),
                root_path: uploads_root,
                volume_uuid: None,
                volume_label: None,
                is_managed_uploads: true,
                allow_disk_delete: true,
            },
        )?;
        repo::folders::create_folder(
            conn,
            &CreateFolder {
                id: "library".into(),
                name: "Photos".into(),
                root_path: outside_root,
                volume_uuid: None,
                volume_label: None,
                is_managed_uploads: false,
                allow_disk_delete: false,
            },
        )?;
        for i in 0..PHOTOS {
            let id = format!("a{i:03}");
            conn.execute(
                "INSERT INTO assets (id, folder_id, kind, primary_file_id, capture_at_ms,
                    is_favorite, is_hidden, thumb_ready, ai_stage, created_at_ms, updated_at_ms)
                 VALUES (?1, 'uploads', 'photo', ?2, ?3, 0, 0, 1, 1, 1000, 1000)",
                params![id, format!("f-{id}"), 1000 + i as i64],
            )?;
            conn.execute(
                "INSERT INTO asset_files (id, asset_id, folder_id, rel_path, file_role, mime_type,
                    extension, file_size, mtime_ms, partial_blake3, is_missing, created_at_ms,
                    updated_at_ms)
                 VALUES (?1, ?2, 'uploads', ?3, 'primary', 'image/jpeg', 'jpg', 7, 1000, ?4, 0,
                    1000, 1000)",
                params![
                    format!("f-{id}"),
                    id,
                    format!("Phone/2026/IMG_{i:03}.jpg"),
                    format!("b3-{id}")
                ],
            )?;
        }
        repo::ai::upsert_ai_model_row(
            conn,
            &AiModelRow {
                model_id: "siglip2-large".into(),
                status: AiModelStatus::Installed,
                local_dir: Some(models_dir),
                bytes_total: 5,
                bytes_downloaded: 5,
                sha256_manifest: None,
                error_message: None,
                updated_at_ms: 1000,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db.shutdown().await.unwrap();
    normalize_folder_path(&outside.to_string_lossy())
}

struct Seen {
    settings: AppSettings,
    folders: Vec<(String, String)>,
    model_dir: Option<String>,
    photos: i64,
}

async fn read_back(db: &DbHandle, paths: &StoragePaths) -> Seen {
    let paths = paths.clone();
    db.read(move |conn| {
        let settings = repo::settings::load_app_settings(conn, &paths)?;
        let mut stmt = conn.prepare("SELECT id, root_path FROM folders ORDER BY id")?;
        let folders = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let model_dir = conn.query_row(
            "SELECT local_dir FROM ai_models WHERE model_id = 'siglip2-large'",
            [],
            |r| r.get(0),
        )?;
        let photos = conn.query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))?;
        Ok(Seen {
            settings,
            folders,
            model_dir,
            photos,
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn an_old_library_moves_and_every_record_follows() {
    let tmp = TempDir::new();
    let root = tmp.0.join("TruongPhoto");
    let outside_root = seed_old_library(&root).await;

    let opened = open_library(root.clone()).await.expect("open");
    assert!(opened.move_error.is_none(), "{:?}", opened.move_error);
    assert_eq!(opened.moved.uploads_files, PHOTOS as u64);
    assert_eq!(opened.moved.thumbnail_files, PHOTOS as u64);
    let new = StoragePaths::shared(root.clone());
    assert_eq!(opened.paths, new);
    // TruongLauncher's sign that the move is done.
    assert!(root.join("layout.json").is_file());

    let seen = read_back(&opened.db, &opened.paths).await;
    assert_eq!(seen.photos, PHOTOS as i64);
    assert_eq!(
        PathBuf::from(&seen.settings.managed_uploads_dir),
        new.managed_uploads_dir
    );
    assert_eq!(
        PathBuf::from(&seen.settings.thumbnails_dir),
        new.thumbnails_dir
    );
    assert_eq!(PathBuf::from(&seen.settings.backup_dir), new.backup_dir);
    assert_eq!(
        PathBuf::from(&seen.settings.map_pmtiles_dir),
        new.map_pmtiles_dir
    );
    assert_eq!(PathBuf::from(&seen.settings.cache_dir), new.cache_dir);
    let uploads_root = normalize_folder_path(&new.managed_uploads_dir.to_string_lossy());
    assert_eq!(
        seen.folders,
        vec![
            ("library".to_string(), outside_root.clone()),
            ("uploads".to_string(), uploads_root.clone()),
        ]
    );
    assert_eq!(
        seen.model_dir.map(PathBuf::from),
        Some(new.models_dir.join("siglip2-large"))
    );
    // Every photo is where its record says.
    for i in 0..PHOTOS {
        let file = PathBuf::from(&uploads_root).join(format!("Phone/2026/IMG_{i:03}.jpg"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), format!("photo {i}"));
    }
    assert!(new.models_dir.join("siglip2-large/model.onnx").is_file());
    assert!(new.vectors_dir.join("faces.f16").is_file());
    assert!(new.cache_dir.join("note").is_file());
    opened.db.shutdown().await.unwrap();

    // The next start changes nothing.
    let again = open_library(root.clone()).await.expect("reopen");
    assert!(again.moved.is_empty());
    let seen = read_back(&again.db, &again.paths).await;
    assert_eq!(seen.photos, PHOTOS as i64);
    assert_eq!(seen.folders[1].1, uploads_root);
    again.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_blocked_move_leaves_the_library_working_where_it_was() {
    let tmp = TempDir::new();
    let root = tmp.0.join("TruongPhoto");
    seed_old_library(&root).await;
    std::fs::create_dir_all(root.join("data/uploads")).unwrap();
    std::fs::write(root.join("data/uploads/stray.jpg"), b"x").unwrap();

    let opened = open_library(root.clone()).await.expect("open");
    assert!(opened.move_error.is_some());
    assert!(opened.moved.is_empty());
    let old = StoragePaths::legacy(root.clone());
    assert_eq!(opened.paths, old);
    assert!(!root.join("layout.json").exists());
    let seen = read_back(&opened.db, &opened.paths).await;
    assert_eq!(seen.photos, PHOTOS as i64);
    assert_eq!(
        PathBuf::from(&seen.settings.managed_uploads_dir),
        old.managed_uploads_dir
    );
    assert_eq!(
        seen.folders[1].1,
        normalize_folder_path(&old.managed_uploads_dir.to_string_lossy())
    );
    assert!(old
        .managed_uploads_dir
        .join("Phone/2026/IMG_000.jpg")
        .is_file());
    opened.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_library_that_wont_open_after_the_move_is_put_back() {
    let tmp = TempDir::new();
    let root = tmp.0.join("TruongPhoto");
    seed_old_library(&root).await;
    // Not a database: the moved copy fails to open, so the move is undone and the old one is
    // tried again (and fails the same way, which is reported).
    std::fs::write(root.join("library.db"), b"not a database at all, just text").unwrap();
    let _ = std::fs::remove_file(root.join("library.db-wal"));
    let _ = std::fs::remove_file(root.join("library.db-shm"));

    assert!(open_library(root.clone()).await.is_err());
    assert!(root.join("library.db").is_file());
    assert!(root.join("uploads/Phone/2026/IMG_000.jpg").is_file());
    assert!(root.join("thumbnails").is_dir());
    assert!(!root.join("data/library.db").exists());
    assert!(!root.join("data/uploads").exists());
    assert!(!root.join("layout.json").exists());
}

/// Moves `items` the way a start that stopped partway left them.
fn cut_move_short(root: &Path, items: &[(&str, &str)]) {
    for (from, to) in items {
        let to = root.join(to);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::rename(root.join(from), to).unwrap();
    }
}

#[tokio::test]
async fn a_move_cut_short_after_the_backups_moved_is_finished() {
    let tmp = TempDir::new();
    let root = tmp.0.join("TruongPhoto");
    seed_old_library(&root).await;
    std::fs::write(root.join("backups/library-20261201.db"), b"snapshot").unwrap();
    cut_move_short(
        &root,
        &[
            ("uploads", "data/uploads"),
            ("backups", "data/backups"),
            ("maps", "data/maps"),
        ],
    );

    let opened = open_library(root.clone()).await.expect("open");
    assert!(opened.move_error.is_none(), "{:?}", opened.move_error);
    let new = StoragePaths::shared(root.clone());
    assert_eq!(opened.paths, new);
    assert!(!root.join("uploads").exists());
    assert!(!root.join("backups").exists());
    assert!(root.join("layout.json").is_file());
    assert!(new.backup_dir.join("library-20261201.db").is_file());
    let seen = read_back(&opened.db, &opened.paths).await;
    assert_eq!(seen.photos, PHOTOS as i64);
    let uploads_root = normalize_folder_path(&new.managed_uploads_dir.to_string_lossy());
    assert_eq!(seen.folders[1].1, uploads_root);
    for i in 0..PHOTOS {
        let file = PathBuf::from(&uploads_root).join(format!("Phone/2026/IMG_{i:03}.jpg"));
        assert!(file.is_file(), "{} missing", file.display());
    }
    opened.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_half_moved_folder_that_cant_be_finished_is_not_opened() {
    let tmp = TempDir::new();
    let root = tmp.0.join("TruongPhoto");
    seed_old_library(&root).await;
    cut_move_short(&root, &[("uploads", "data/uploads")]);
    // Something else blocks the rest of the move.
    std::fs::create_dir_all(root.join("cache/thumbnails/zz")).unwrap();
    std::fs::write(root.join("cache/thumbnails/zz/other.webp"), b"x").unwrap();

    assert!(open_library(root.clone()).await.is_err());
    // The old layout was not opened: no empty uploads folder was made in its place, and every
    // photo is still where the move put it.
    assert!(!root.join("uploads").exists());
    assert!(root.join("library.db").is_file());
    assert!(root.join("data/uploads/Phone/2026/IMG_000.jpg").is_file());
    assert!(!root.join("layout.json").exists());
}
