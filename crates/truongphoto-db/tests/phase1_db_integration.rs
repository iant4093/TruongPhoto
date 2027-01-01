use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use truongphoto_core::models::{
    AlbumPermission, AlbumSharePermission, AlbumSortOrder, AssetKind, CacheEntryKind, FileRole,
    LruCacheEntry, PhotoMetaView, PlaybackMode, TagSource, TagState, UpdateOverridesRequest,
    VideoMetaView,
};
use truongphoto_core::rbac::{RbacScope, Role};
use truongphoto_db::repo::assets::AssetListQuery;
use truongphoto_db::repo::folders::CreateFolder;
use truongphoto_db::repo::ingest::IngestedFileData;
use truongphoto_db::repo::users::CreateUser;
use truongphoto_db::{repo, DbHandle};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("tp-db-p1-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn seed_folder(conn: &Connection, id: &str, name: &str, root: &str, allow_disk_delete: bool) {
    repo::folders::create_folder(
        conn,
        &CreateFolder {
            id: id.to_string(),
            name: name.to_string(),
            root_path: root.to_string(),
            volume_uuid: Some(format!("vol-{id}")),
            volume_label: Some("TestVol".to_string()),
            is_managed_uploads: false,
            allow_disk_delete,
        },
    )
    .expect("create folder");
}

fn seed_user(conn: &Connection, id: &str, username: &str, display_name: &str, role: Role) {
    repo::users::create_user(
        conn,
        &CreateUser {
            id: id.to_string(),
            username: username.to_string(),
            display_name: display_name.to_string(),
            role,
            pin_hash: "phc-test".to_string(),
            avatar_color: "#4a4a4a".to_string(),
        },
    )
    .expect("create user");
}

fn make_still_ingest(
    folder_id: &str,
    rel_path: &str,
    ext: &str,
    capture_at_ms: i64,
    cid: Option<&str>,
    is_raw: bool,
) -> IngestedFileData {
    let path = Path::new(rel_path);
    let parent_dir = path
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let lower_stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    IngestedFileData {
        asset_id_hint: None,
        folder_id: folder_id.to_string(),
        rel_path: rel_path.to_string(),
        mime_type: if is_raw {
            "image/x-canon-cr3".to_string()
        } else {
            "image/jpeg".to_string()
        },
        extension: ext.to_string(),
        file_size: 4096,
        mtime_ms: capture_at_ms,
        content_blake3: None,
        partial_blake3: format!("blake3-{rel_path}"),
        capture_at_ms,
        capture_tz_offset_m: None,
        width: Some(4032),
        height: Some(3024),
        duration_ms: None,
        thumb_rel_path: Some(format!("th/{lower_stem}.webp")),
        thumb_ready: !is_raw,
        dhash64: None,
        photo_meta: Some(PhotoMetaView {
            camera_make: Some("Apple".to_string()),
            camera_model: Some("iPhone 16 Pro".to_string()),
            taken_at_ms: Some(capture_at_ms),
            ..Default::default()
        }),
        raw_exif_json: None,
        video_meta: None,
        raw_probe_json: None,
        content_identifier: cid.map(ToString::to_string),
        embedded_video_offset: None,
        embedded_video_length: None,
        is_raw,
        is_video: false,
        is_livp: false,
        parent_dir,
        lower_stem,
    }
}

fn make_video_ingest(
    folder_id: &str,
    rel_path: &str,
    ext: &str,
    capture_at_ms: i64,
    duration_ms: i64,
    cid: Option<&str>,
) -> IngestedFileData {
    let path = Path::new(rel_path);
    let parent_dir = path
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let lower_stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    IngestedFileData {
        asset_id_hint: None,
        folder_id: folder_id.to_string(),
        rel_path: rel_path.to_string(),
        mime_type: "video/quicktime".to_string(),
        extension: ext.to_string(),
        file_size: 16_384,
        mtime_ms: capture_at_ms,
        content_blake3: None,
        partial_blake3: format!("blake3-{rel_path}"),
        capture_at_ms,
        capture_tz_offset_m: None,
        width: Some(1920),
        height: Some(1080),
        duration_ms: Some(duration_ms),
        thumb_rel_path: Some(format!("th/{lower_stem}-vid.webp")),
        thumb_ready: true,
        dhash64: None,
        photo_meta: None,
        raw_exif_json: None,
        video_meta: Some(VideoMetaView {
            duration_ms,
            video_codec: Some("h264".to_string()),
            bit_depth: Some(8),
            taken_at_ms: Some(capture_at_ms),
            ..Default::default()
        }),
        raw_probe_json: None,
        content_identifier: cid.map(ToString::to_string),
        embedded_video_offset: None,
        embedded_video_length: None,
        is_raw: false,
        is_video: true,
        is_livp: false,
        parent_dir,
        lower_stem,
    }
}

#[tokio::test]
async fn migration_0002_histograms_and_lru_cache_eviction() {
    let tmp = TempDir::new();
    let db_path = tmp.path().join("library.db");

    let db1 = DbHandle::open(&db_path).expect("open db");
    let migrations: Vec<(i64, String)> = db1
        .read(|conn| {
            let mut stmt =
                conn.prepare("SELECT version, name FROM schema_migrations ORDER BY version ASC")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("read migrations");
    assert_eq!(
        migrations,
        vec![
            (1, "0001_initial".to_string()),
            (2, "0002_phase1_media".to_string()),
            (3, "0003_phase2_ai".to_string()),
            (4, "0004_phase3_chat_map".to_string()),
            (5, "0005_r5_perf_indexes".to_string()),
            (6, "0006_universal_stacks".to_string()),
            (7, "0007_face_quality".to_string()),
            (8, "0008_asset_avg_rgb".to_string()),
            (9, "0009_ai_model_choices".to_string()),
            (10, "0010_merge_dupes_thumbhash".to_string()),
            (11, "0011_asset_sharpness".to_string()),
            (12, "0012_album_public_links".to_string()),
            (13, "0013_cleanup_smart_albums_links".to_string()),
            (14, "0014_stack_covers".to_string()),
            (15, "0015_purge_claim".to_string()),
            (16, "0016_ai_skipped_assets".to_string()),
            (17, "0017_drop_asset_histograms".to_string()),
            (18, "0018_vision_embeddings_asset_index".to_string()),
            (19, "0019_runtime_compatibility".to_string()),
            (20, "0020_people_review".to_string()),
            (21, "0021_library_facets".to_string()),
            (22, "0022_scanned_content".to_string()),
            (23, "0023_cache_usage".to_string()),
            (24, "0024_paired_folders".to_string()),
        ]
    );
    db1.shutdown().await.expect("shutdown db1");

    // Reopen idempotently and test histograms + LRU cache CRUD/eviction.
    let db = DbHandle::open(&db_path).expect("reopen db");
    db.write(|conn| {
        seed_folder(conn, "f1", "Photos", "/tmp/photos", false);
        let asset_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest("f1", "a.jpg", "jpg", 1_700_000_000_000, None, false),
        )?;

        // Histograms are no longer stored: the detail endpoint computes one from the thumbnail.
        let detail = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &asset_id)?
            .expect("asset detail");
        assert_eq!(detail.histogram, None);
        let histogram_tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'asset_histograms'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(histogram_tables, 0);

        repo::cache::upsert_cache_entry(
            conn,
            &LruCacheEntry {
                cache_key: "k-old".to_string(),
                asset_id: Some(asset_id.clone()),
                kind: CacheEntryKind::Preview2048,
                rel_path: "previews/old.webp".to_string(),
                size_bytes: 1_000,
                last_accessed_ms: 100,
                created_at_ms: 100,
            },
        )?;
        repo::cache::upsert_cache_entry(
            conn,
            &LruCacheEntry {
                cache_key: "k-mid".to_string(),
                asset_id: Some(asset_id.clone()),
                kind: CacheEntryKind::RawFull,
                rel_path: "raw/mid.jpg".to_string(),
                size_bytes: 2_000,
                last_accessed_ms: 200,
                created_at_ms: 200,
            },
        )?;
        repo::cache::upsert_cache_entry(
            conn,
            &LruCacheEntry {
                cache_key: "k-new".to_string(),
                asset_id: Some(asset_id.clone()),
                kind: CacheEntryKind::HlsProxy,
                rel_path: "hls/new".to_string(),
                size_bytes: 3_000,
                last_accessed_ms: 300,
                created_at_ms: 300,
            },
        )?;

        assert_eq!(repo::cache::total_cache_bytes(conn)?, 6_000);

        // Touch k-old so k-mid becomes oldest!
        repo::cache::touch_cache_entry(conn, "k-old", 400)?;
        assert_eq!(
            repo::cache::get_cache_entry(conn, "k-old")?
                .expect("k-old")
                .last_accessed_ms,
            400
        );

        let victims = repo::cache::pop_oldest_entries_to_free(conn, 2_500, None)?;
        let victim_keys: Vec<&str> = victims.iter().map(|v| v.cache_key.as_str()).collect();
        assert_eq!(victim_keys, vec!["k-mid", "k-new"]);
        assert_eq!(repo::cache::total_cache_bytes(conn)?, 1_000);

        let removed = repo::cache::remove_cache_entries_for_asset(conn, &asset_id)?;
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].cache_key, "k-old");
        assert_eq!(repo::cache::total_cache_bytes(conn)?, 0);

        Ok(())
    })
    .await
    .expect("histogram and lru cache checks");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn idempotent_stacking_both_orders_and_duration_guard() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).expect("open db");

    db.write(|conn| {
        seed_folder(conn, "f1", "CameraRoll", "/tmp/roll", false);
        seed_user(conn, "u1", "alice", "Alice", Role::Contributor);

        // 1A. Live Photo: .MOV arrives FIRST, then .JPG arrives SECOND (with different edited stem + matching ContentIdentifier).
        let mov_first_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_video_ingest(
                "f1",
                "trip/IMG_1024.MOV",
                "mov",
                1_700_000_000_000,
                2_400,
                Some("CID-APPLE-1"),
            ),
        )?;
        // Attach a tag and favorite to the temp video asset to verify merge preserves them.
        repo::tags::add_user_tag(conn, &RbacScope::AdminAll, &mov_first_id, "u1", "live-tag")?;
        repo::assets::set_asset_favorite(conn, &RbacScope::AdminAll, &mov_first_id, true)?;

        let merged_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "trip/IMG_E1024.JPG",
                "jpg",
                1_700_000_000_000,
                Some("CID-APPLE-1"),
                false,
            ),
        )?;
        assert_ne!(merged_id, mov_first_id);
        let detail_a = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &merged_id)?
            .expect("merged live_photo detail");
        assert_eq!(detail_a.summary.kind, AssetKind::LivePhoto);
        assert!(detail_a.summary.is_favorite);
        assert_eq!(detail_a.files.len(), 2);
        assert_eq!(detail_a.files[0].file_role, FileRole::Primary);
        assert_eq!(detail_a.files[1].file_role, FileRole::LiveVideo);
        assert_eq!(detail_a.tags.len(), 1);
        assert_eq!(detail_a.tags[0].tag, "live-tag");
        assert!(detail_a.playback.live_video_url.is_some());

        // Temp video asset should be gone
        assert!(
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &mov_first_id)?.is_none()
        );

        // 1B. Live Photo: .JPG arrives FIRST, then .MOV arrives SECOND.
        let jpg_first_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "trip/IMG_2000.JPG",
                "jpg",
                1_700_000_010_000,
                Some("CID-APPLE-2"),
                false,
            ),
        )?;
        let mov_second_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_video_ingest(
                "f1",
                "trip/IMG_2000.MOV",
                "mov",
                1_700_000_010_000,
                1_900,
                Some("CID-APPLE-2"),
            ),
        )?;
        assert_eq!(jpg_first_id, mov_second_id);
        let detail_b = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &jpg_first_id)?
            .expect("jpg-first live_photo");
        assert_eq!(detail_b.summary.kind, AssetKind::LivePhoto);
        assert_eq!(detail_b.files.len(), 2);

        // 1C. 30-second video with same stem and NO ContentIdentifier must NOT collapse!
        let still_30s_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "trip/DSC_0099.JPG",
                "jpg",
                1_700_000_020_000,
                None,
                false,
            ),
        )?;
        let vid_30s_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_video_ingest(
                "f1",
                "trip/DSC_0099.MP4",
                "mp4",
                1_700_000_020_000,
                30_000,
                None,
            ),
        )?;
        assert_ne!(still_30s_id, vid_30s_id);
        assert_eq!(
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &still_30s_id)?
                .unwrap()
                .summary
                .kind,
            AssetKind::Photo
        );
        let vid_detail =
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &vid_30s_id)?.unwrap();
        assert_eq!(vid_detail.summary.kind, AssetKind::Video);
        assert_eq!(vid_detail.playback.mode, PlaybackMode::Direct);

        // 2A. RAW + JPG pair: .CR3 first, then .JPG
        let cr3_first = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "raw/IMG_500.CR3",
                "cr3",
                1_700_000_030_000,
                None,
                true,
            ),
        )?;
        let jpg_second = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "raw/IMG_500.JPG",
                "jpg",
                1_700_000_030_000,
                None,
                false,
            ),
        )?;
        assert_eq!(cr3_first, jpg_second);
        let raw_stack_a =
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &cr3_first)?.unwrap();
        assert_eq!(raw_stack_a.summary.kind, AssetKind::RawJpgStack);
        assert!(raw_stack_a.summary.thumb_ready);
        assert!(raw_stack_a.playback.has_raw);
        assert_eq!(raw_stack_a.files[0].file_role, FileRole::Raw);
        assert_eq!(raw_stack_a.files[1].file_role, FileRole::JpegCompanion);

        // 2B. RAW + JPG pair: .JPG first, then .CR3
        let jpg_first = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "raw/IMG_501.JPG",
                "jpg",
                1_700_000_040_000,
                None,
                false,
            ),
        )?;
        let cr3_second = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "raw/IMG_501.CR3",
                "cr3",
                1_700_000_040_000,
                None,
                true,
            ),
        )?;
        assert_eq!(jpg_first, cr3_second);
        let raw_stack_b =
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &jpg_first)?.unwrap();
        assert_eq!(raw_stack_b.summary.kind, AssetKind::RawJpgStack);
        assert_eq!(raw_stack_b.files[0].file_role, FileRole::Raw);
        assert_eq!(raw_stack_b.files[1].file_role, FileRole::JpegCompanion);

        // 3. Re-ingesting the same path is idempotent
        let cr3_repeat = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest(
                "f1",
                "raw/IMG_501.CR3",
                "cr3",
                1_700_000_040_000,
                None,
                true,
            ),
        )?;
        assert_eq!(cr3_repeat, jpg_first);

        // 4. cleanup_missing_files downgrades split live_photo -> photo
        let live_mov_file_id = detail_b.files[1].id.clone();
        repo::ingest::mark_files_missing(conn, &[live_mov_file_id], 1_700_000_050_000)?;
        let cleaned = repo::ingest::cleanup_missing_files(conn, "f1", 1_700_000_051_000)?;
        assert_eq!(cleaned, 1);
        let downgraded =
            repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &jpg_first_id)?.unwrap();
        assert_eq!(downgraded.summary.kind, AssetKind::Photo);
        assert_eq!(downgraded.files.len(), 1);
        assert_eq!(downgraded.files[0].file_role, FileRole::Primary);

        Ok(())
    })
    .await
    .expect("idempotent stacking test");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn move_rename_relinking_preserves_asset_id_and_user_data() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).expect("open db");

    db.write(|conn| {
        seed_folder(conn, "f1", "Folder1", "/tmp/f1", false);
        seed_folder(conn, "f2", "Folder2", "/tmp/f2", false);
        seed_user(conn, "u1", "ian", "Ian", Role::Admin);

        let mut data =
            make_still_ingest("f1", "old/photo.jpg", "jpg", 1_700_000_000_000, None, false);
        data.partial_blake3 = "deadbeef-partial-hash".to_string();
        data.file_size = 98_765;

        let asset_id = repo::ingest::reconcile_ingested_file(conn, &data)?;

        repo::assets::set_asset_favorite(conn, &RbacScope::AdminAll, &asset_id, true)?;
        repo::assets::upsert_user_overrides(
            conn,
            &RbacScope::AdminAll,
            &asset_id,
            "u1",
            &UpdateOverridesRequest {
                title: Some("Saved Title".to_string()),
                rating: Some(5),
                ..Default::default()
            },
        )?;
        repo::tags::add_user_tag(conn, &RbacScope::AdminAll, &asset_id, "u1", "vacation")?;
        let album = repo::albums::create_album(
            conn,
            "u1",
            "Memories",
            None,
            std::slice::from_ref(&asset_id),
            &RbacScope::AdminAll,
        )?;

        let index = repo::ingest::list_folder_file_index(conn, "f1")?;
        let entry = index.get("old/photo.jpg").expect("indexed file");
        repo::ingest::mark_files_missing(
            conn,
            std::slice::from_ref(&entry.file_id),
            1_700_000_010_000,
        )?;

        let missing = repo::ingest::find_missing_by_fingerprint(
            conn,
            "f1",
            "deadbeef-partial-hash",
            98_765,
            None,
            0,
        )?
        .expect("find missing by partial_blake3 + size");
        let relinked_asset_id = repo::ingest::relink_moved_file(
            conn,
            &missing.file_id,
            "f2",
            "moved/renamed.jpg",
            1_700_000_020_000,
            1_700_000_020_000,
        )?;

        assert_eq!(relinked_asset_id, asset_id);

        let detail = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &asset_id)?
            .expect("detail after relink");
        assert_eq!(detail.summary.folder_id, "f2");
        assert!(detail.summary.is_favorite);
        assert_eq!(detail.summary.title.as_deref(), Some("Saved Title"));
        assert_eq!(detail.summary.rating, Some(5));
        assert_eq!(detail.tags.len(), 1);
        assert_eq!(detail.tags[0].tag, "vacation");
        assert_eq!(detail.album_ids, vec![album.id]);
        assert_eq!(detail.files[0].rel_path, "moved/renamed.jpg");
        assert!(!detail.files[0].is_missing);

        Ok(())
    })
    .await
    .expect("relink test");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn albums_crud_share_rbac_and_tags_and_trash_purge() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).expect("open db");

    db.write(|conn| {
        seed_folder(conn, "f1", "PublicFamily", "/tmp/f1", false);
        seed_folder(conn, "f2", "PrivateAdmin", "/tmp/f2", true);
        seed_user(conn, "u-admin", "admin", "Admin", Role::Admin);
        seed_user(conn, "u-contrib", "contrib", "Contributor", Role::Contributor);
        seed_user(conn, "u-viewer", "viewer", "Viewer", Role::Viewer);

        repo::users::replace_user_folder_acls(conn, "u-contrib", &["f1".to_string()])?;
        repo::users::replace_user_folder_acls(conn, "u-viewer", &["f1".to_string()])?;

        let a1 = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest("f1", "p1.jpg", "jpg", 1_700_000_100_000, None, false),
        )?;
        let a2 = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest("f2", "p2.jpg", "jpg", 1_700_000_200_000, None, false),
        )?;

        // Before_ms scrubber jump test
        let (jumped, _, total_before) = repo::assets::list_assets(
            conn,
            &RbacScope::AdminAll,
            &AssetListQuery {
                before_ms: Some(1_700_000_150_000),
                ..Default::default()
            },
        )?;
        assert_eq!(total_before, 1);
        assert_eq!(jumped[0].id, a1);

        conn.execute(
            "UPDATE assets SET thumb_ready = 1, thumb_rel_path = CASE id WHEN ?1 THEN 'first.webp' ELSE 'second.webp' END WHERE id IN (?1,?2)",
            rusqlite::params![a1, a2],
        )?;
        // Album CRUD + RBAC filtering
        let album = repo::albums::create_album(
            conn,
            "u-admin",
            "Holiday",
            Some("Family trip"),
            &[a2.clone(), a1.clone()],
            &RbacScope::AdminAll,
        )?;
        assert_eq!(album.asset_count, 2);
        assert_eq!(album.cover_thumb_v, Some(repo::assets::thumb_version("second.webp")));
        assert_eq!(album.cover_asset_id.as_deref(), Some(a2.as_str()));

        let shares = repo::albums::replace_album_shares(
            conn,
            &album.id,
            "u-admin",
            &[
                ("u-viewer".to_string(), AlbumSharePermission::View),
                ("u-contrib".to_string(), AlbumSharePermission::Contribute),
            ],
        )?;
        assert_eq!(shares.len(), 2);
        assert_eq!(repo::albums::list_shareable_users(conn)?.len(), 3);

        let viewer_scope = RbacScope::RestrictedFolders(vec!["f1".to_string()]);
        assert_eq!(repo::albums::list_albums(conn, "u-viewer", &viewer_scope)?.len(), 1);
        assert!(repo::albums::list_albums_filtered(conn, "u-viewer", &viewer_scope, true)?.is_empty());
        let targets = repo::albums::list_albums_filtered(conn, "u-contrib", &viewer_scope, true)?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, album.id);
        assert_eq!(targets[0].cover_asset_id.as_deref(), Some(a1.as_str()));
        assert_eq!(targets[0].cover_thumb_v, Some(repo::assets::thumb_version("first.webp")));
        assert_eq!(targets[0].asset_count, 1);
        assert_eq!(repo::albums::list_albums_filtered(conn, "u-admin", &RbacScope::AdminAll, true)?.len(), 1);
        let viewer_detail = repo::albums::get_album_detail(
            conn,
            &album.id,
            "u-viewer",
            Role::Viewer,
            &viewer_scope,
        )?
        .expect("viewer can open shared album");
        assert_eq!(viewer_detail.permission, AlbumPermission::View);
        assert_eq!(viewer_detail.assets.len(), 1);
        assert_eq!(viewer_detail.assets[0].id, a1);
        // a2 (the chosen cover) is in f2, hidden from the viewer: they get the photo they can see.
        assert_eq!(viewer_detail.album.cover_thumb_v, targets[0].cover_thumb_v);
        assert_eq!(viewer_detail.album.cover_asset_id.as_deref(), Some(a1.as_str()));

        let viewer_grid = repo::albums::get_album_grid(
            conn, &album.id, "u-viewer", Role::Viewer, &viewer_scope,
        )?.expect("viewer can open shared album grid");
        assert_eq!(viewer_grid.permission, viewer_detail.permission);
        assert_eq!(viewer_grid.album, viewer_detail.album);
        assert_eq!(viewer_grid.shares, viewer_detail.shares);
        assert_eq!(viewer_grid.layout.ids, vec![a1.clone()]);
        assert_eq!(viewer_grid.layout.total_count, 1);

        // Contributor with contribute permission cannot add an asset from restricted f2
        let added_restricted = repo::albums::add_album_assets(
            conn,
            &album.id,
            "u-contrib",
            std::slice::from_ref(&a2),
            &viewer_scope,
        )?;
        assert_eq!(added_restricted, 0);

        let updated_album = repo::albums::update_album(
            conn,
            &album.id,
            Some("Holiday 2026"),
            None,
            Some(&a1),
            Some(AlbumSortOrder::Custom),
            &RbacScope::AdminAll,
        )?
        .expect("updated album");
        assert_eq!(updated_album.title, "Holiday 2026");
        assert_eq!(updated_album.sort_order, "custom");

        // Compact grids must retain the same order and visible rows as full details.
        for sort in [AlbumSortOrder::CaptureAsc, AlbumSortOrder::CaptureDesc, AlbumSortOrder::AddedDesc, AlbumSortOrder::Custom] {
            repo::albums::update_album(conn, &album.id, None, None, None, Some(sort), &RbacScope::AdminAll)?;
            let full = repo::albums::get_album_detail(conn, &album.id, "u-admin", Role::Admin, &RbacScope::AdminAll)?.unwrap();
            let grid = repo::albums::get_album_grid(conn, &album.id, "u-admin", Role::Admin, &RbacScope::AdminAll)?.unwrap();
            assert_eq!(grid.album, full.album);
            assert_eq!(grid.shares, full.shares);
            assert_eq!(grid.permission, full.permission);
            assert_eq!(grid.layout.ids.len(), 2);
            for (i, item) in full.assets.iter().enumerate() {
                assert_eq!(grid.layout.ids[i], item.id);
                assert_eq!(grid.layout.capture_at_ms[i], item.capture_at_ms);
                assert_eq!(grid.layout.kind_names[grid.layout.kinds[i] as usize], item.kind);
                assert_eq!(grid.layout.flags[i] & 1 != 0, item.is_favorite);
            }
        }

        // Tags: rejecting AI tag sets state='rejected', removing user tag deletes row
        conn.execute(
            "INSERT INTO media_tags (asset_id, tag, source, state, confidence, created_at_ms, updated_at_ms)
             VALUES (?1, 'sunset', 'ai', 'active', 0.91, 1000, 1000)",
            params![a1],
        )?;
        let tags_after_add =
            repo::tags::add_user_tag(conn, &viewer_scope, &a1, "u-contrib", "beach")?
                .expect("asset visible");
        assert_eq!(tags_after_add.len(), 2);

        let tags_after_reject =
            repo::tags::remove_or_reject_tag(conn, &viewer_scope, &a1, "sunset")?.unwrap();
        assert_eq!(tags_after_reject.len(), 1);
        assert_eq!(tags_after_reject[0].tag, "beach");
        assert_eq!(tags_after_reject[0].source, TagSource::User);

        let ai_state: String = conn.query_row(
            "SELECT state FROM media_tags WHERE asset_id = ?1 AND tag = 'sunset'",
            params![a1],
            |r| r.get(0),
        )?;
        assert_eq!(ai_state, TagState::Rejected.as_str());

        let tags_after_user_del =
            repo::tags::remove_or_reject_tag(conn, &viewer_scope, &a1, "beach")?.unwrap();
        assert!(tags_after_user_del.is_empty());
        let user_row_exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM media_tags WHERE asset_id = ?1 AND tag = 'beach'",
                params![a1],
                |r| r.get(0),
            )
            .optional()?;
        assert!(user_row_exists.is_none());

        // Non-destructive partial overrides
        repo::assets::upsert_user_overrides(
            conn,
            &viewer_scope,
            &a1,
            "u-contrib",
            &UpdateOverridesRequest {
                title: Some("Beach Sunset".to_string()),
                description: Some("Keep me".to_string()),
                ..Default::default()
            },
        )?;
        repo::assets::upsert_user_overrides(
            conn,
            &viewer_scope,
            &a1,
            "u-contrib",
            &UpdateOverridesRequest {
                rating: Some(4),
                ..Default::default()
            },
        )?;
        let a1_detail = repo::assets::get_asset_detail(conn, &viewer_scope, &a1)?.unwrap();
        let ov = a1_detail.overrides.expect("overrides");
        assert_eq!(ov.title.as_deref(), Some("Beach Sunset"));
        assert_eq!(ov.description.as_deref(), Some("Keep me"));
        assert_eq!(ov.rating, Some(4));

        // Trash, Restore, Expired Trash & Purge (hide_only vs hard delete)
        let trashed_a1 = repo::assets::soft_delete_assets(
            conn,
            &RbacScope::AdminAll,
            "u-admin",
            std::slice::from_ref(&a1),
            1_000_000,
        )?;
        let trashed_a2 = repo::assets::soft_delete_assets(
            conn,
            &RbacScope::AdminAll,
            "u-admin",
            std::slice::from_ref(&a2),
            1_000_500,
        )?;
        assert_eq!(trashed_a1 + trashed_a2, 2);
        assert_eq!(
            repo::assets::list_expired_trash(conn, 1_000_200)?,
            vec![a1.clone()]
        );
        assert_eq!(
            repo::assets::list_expired_trash(conn, 1_000_500)?,
            vec![a1.clone(), a2.clone()]
        );

        let candidates = repo::assets::get_assets_for_purge(conn, None)?;
        assert_eq!(candidates.len(), 2);
        let disk = candidates.iter().find(|c| c.allow_disk_delete).unwrap();
        assert_eq!(repo::assets::purge_headers(conn,None,1_000_200)?.len(),1);
        assert!(repo::assets::still_purgeable(conn, disk)?);
        let mut earlier = disk.clone();
        earlier.deleted_at_ms -= 1;
        assert!(!repo::assets::claim_for_file_move(conn, &earlier)?);
        let mut moved = disk.clone();
        moved.folder_root_path.push_str("/moved");
        assert!(!repo::assets::claim_for_file_move(conn,&moved)?);
        conn.execute("UPDATE folders SET allow_disk_delete=0 WHERE id=?1", [&disk.folder_id])?;
        assert!(!repo::assets::claim_for_file_move(conn, disk)?);
        conn.execute("UPDATE folders SET allow_disk_delete=1 WHERE id=?1", [&disk.folder_id])?;
        assert!(repo::assets::claim_for_file_move(conn, disk)?);
        assert!(!repo::assets::claim_for_file_move(conn, disk)?);
        repo::assets::release_purge_claim(conn, &disk.asset_id)?;
        assert!(repo::assets::claim_for_file_move(conn, disk)?);
        assert_eq!(repo::assets::clear_stale_purge_claims(conn)?, 1);
        let partial = repo::assets::get_assets_for_purge(conn,Some(std::slice::from_ref(&disk.asset_id)))?.remove(0);
        let previews = repo::assets::trash_previews(conn, &RbacScope::AdminAll)?;
        assert!(previews.iter().any(|item| item.id == disk.asset_id && item.allow_disk_delete && item.purge_pending));
        assert!(previews.iter().any(|item| item.id == a1 && !item.allow_disk_delete && !item.purge_pending));
        assert_eq!(partial.purge_claim, 2);
        assert!(repo::assets::claim_for_file_move(conn, &partial)?);
        for c in candidates {
            repo::assets::delete_purged_asset_records(conn, &c.asset_id, !c.allow_disk_delete)?;
        }

        // a1 in f1 (allow_disk_delete=false) is hidden (not in timeline, not in trash, asset_files preserved)
        assert!(repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &a1)?.is_none());
        assert_eq!(repo::assets::list_trash(conn, &RbacScope::AdminAll)?.1, 0);
        let a1_files: i64 = conn.query_row(
            "SELECT COUNT(*) FROM asset_files WHERE asset_id = ?1",
            params![a1],
            |r| r.get(0),
        )?;
        assert_eq!(a1_files, 1);

        // a2 in f2 (allow_disk_delete=true) is completely deleted
        let a2_exists: Option<i64> = conn
            .query_row("SELECT 1 FROM assets WHERE id = ?1", params![a2], |r| r.get(0))
            .optional()?;
        assert!(a2_exists.is_none());

        assert!(repo::albums::delete_album(conn, &album.id)?);

        Ok(())
    })
    .await
    .expect("albums, tags, overrides, trash/purge test");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn same_size_edits_refresh_while_known_copies_and_unverified_trash_stay_safe() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{
            find_missing_by_fingerprint, get_folder_file_by_rel_path, list_present_by_fingerprint,
            reconcile_ingested_file, touch_unchanged_file, ContentMatch,
        };
        seed_folder(conn, "f1", "Folder1", "/tmp/f1", false);
        let mut data = make_still_ingest("f1", "one.jpg", "jpg", 1000, None, false);
        data.file_size = 500_000;
        data.content_blake3 = Some([1; 32]);
        let id = reconcile_ingested_file(conn, &data)?;
        let initial = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?.unwrap();
        let original_version = initial.summary.thumb_v.unwrap();
        assert_eq!(
            initial.playback.thumb_url,
            format!("/api/media/{id}/thumb?v={original_version}")
        );
        let get = || get_folder_file_by_rel_path(conn, "f1", "one.jpg").map(|f| f.unwrap());
        let old = get()?;
        let sample = &data.partial_blake3;
        assert_eq!(
            old.compare(data.file_size, sample, data.content_blake3),
            ContentMatch::Same
        );
        assert_eq!(
            old.compare(data.file_size, sample, Some([2; 32])),
            ContentMatch::Different
        );
        assert_eq!(
            old.compare(data.file_size, sample, None),
            ContentMatch::Unverified
        );
        assert!(
            list_present_by_fingerprint(conn, sample, data.file_size, Some([2; 32]), 1000)?
                .is_empty()
        );
        assert_eq!(
            list_present_by_fingerprint(conn, sample, data.file_size, data.content_blake3, 3000)?
                .len(),
            1
        );
        assert_eq!(touch_unchanged_file(conn, &old, 2000)?.as_ref(), Some(&id));
        assert!(touch_unchanged_file(conn, &old, 3000)?.is_none());
        conn.execute("UPDATE assets SET deleted_at_ms=123 WHERE id=?1", [&id])?;
        data.content_blake3 = Some([2; 32]);
        data.mtime_ms = 4000;
        data.thumb_rel_path = Some("th/new.webp".into());
        let rev = || {
            conn.query_row(
                "SELECT media_revision FROM assets WHERE id=?1",
                [&id],
                |r| r.get::<_, i64>(0),
            )
        };
        let before = rev()?;
        assert_eq!(reconcile_ingested_file(conn, &data)?, id);
        assert_eq!(rev()?, before + 1);
        assert!(!get()?.trashed);
        let detail = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?.unwrap();
        let current = repo::assets::thumb_version("th/new.webp");
        assert_ne!(original_version, current);
        assert_eq!(detail.summary.thumb_v, Some(current));
        assert_eq!(
            detail.playback.thumb_url,
            format!("/api/media/{id}/thumb?v={current}")
        );
        assert_eq!(detail.files[0].content_blake3, data.content_blake3);
        assert_eq!(get()?.mtime_ms, 4000);
        conn.execute("UPDATE assets SET deleted_at_ms=456 WHERE id=?1", [&id])?;
        conn.execute(
            "UPDATE asset_files SET content_blake3=NULL WHERE asset_id=?1",
            [&id],
        )?;
        data.mtime_ms = 5000;
        assert_eq!(reconcile_ingested_file(conn, &data)?, id);
        assert!(get()?.trashed);
        assert!(get()?.rescan_required);
        assert_eq!(get()?.mtime_ms, 4000);
        assert!(touch_unchanged_file(conn, &get()?, 5000)?.is_none());
        conn.execute("UPDATE assets SET deleted_at_ms=NULL WHERE id=?1", [&id])?;
        assert_eq!(reconcile_ingested_file(conn, &data)?, id);
        assert_eq!(get()?.mtime_ms, 5000);
        assert!(!get()?.rescan_required);
        assert_eq!(rev()?, before + 2);
        repo::ingest::mark_files_missing(conn, &[old.file_id], 6000)?;
        let find =
            |key, time| find_missing_by_fingerprint(conn, "f1", sample, data.file_size, key, time);
        assert!(find(Some([1; 32]), 5000)?.is_none());
        assert_eq!(find(Some([2; 32]), 7000)?.unwrap().asset_id, id);
        conn.execute(
            "UPDATE asset_files SET content_blake3=NULL WHERE asset_id=?1",
            [&id],
        )?;
        assert!(find(data.content_blake3, 7000)?.is_none());
        assert_eq!(find(data.content_blake3, 5000)?.unwrap().asset_id, id);
        Ok(())
    })
    .await
    .unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn paired_raw_edits_keep_the_visible_companion_and_its_face_choices() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{media_revision, reconcile_scanned_file};
        seed_folder(conn, "f1", "Photos", "/tmp/f1", false);
        for raw_first in [true, false] {
            let name = if raw_first { "raw_first" } else { "jpeg_first" };
            let mut raw = make_still_ingest("f1", &format!("{name}.CR3"), "cr3", 100, None, true);
            raw.thumb_rel_path = Some(format!("th/{name}-raw.webp"));
            raw.thumb_ready = true;
            raw.width = Some(720);
            raw.height = Some(480);
            raw.dhash64 = Some(41);
            let mut jpg = make_still_ingest("f1", &format!("{name}.JPG"), "jpg", 200, None, false);
            jpg.dhash64 = Some(42);
            let stats = repo::assets::ThumbStatsRow {avg_rgb: 87, thumbhash: vec![5,4], sharpness: 33.0};
            let (first, second) = if raw_first { (&raw, &jpg) } else { (&jpg, &raw) };
            let tx = conn.transaction()?;
            let id = reconcile_scanned_file(&tx, first, Some(&stats))?.asset_id;
            let cache = LruCacheEntry {
                cache_key: format!("preview_2048:{id}"), asset_id: Some(id.clone()),
                kind: CacheEntryKind::Preview2048, rel_path: format!("previews/{id}.webp"),
                size_bytes: 100, last_accessed_ms: 2, created_at_ms: 1,
            };
            repo::cache::upsert_cache_entry(&tx,&cache)?;
            tx.execute("UPDATE assets SET is_favorite=1 WHERE id=?1",[&id])?;
            tx.execute("INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
               VALUES(?1,?1,0.1,0.1,0.2,0.2,0.95,?2,'manual',1,1,1)",params![id,i64::from(raw_first)])?;
            tx.commit()?;
            let ignored = |cx: &Connection|cx.query_row("SELECT count(*) FROM faces WHERE asset_id=?1 AND ignored=1",[&id],|r|r.get::<_,i64>(0));
            for commit in [false,true] {
                let tx=conn.transaction()?;
                let paired = reconcile_scanned_file(&tx,second, Some(&stats))?;
                assert_eq!(paired.asset_id,id);
                assert!(paired.replaced);
                assert_eq!(paired.obsolete_cache.len(),1);
                assert_eq!(paired.obsolete_thumbnails, [raw.thumb_rel_path.clone().unwrap()]);
                assert_eq!(media_revision(&tx,&id)?,1);
                assert_eq!(ignored(&tx)?,i64::from(!raw_first));
                if commit {
                    tx.commit()?;
                }else{
                    tx.rollback()?;
                    assert_eq!(ignored(conn)?,1);
                    assert_eq!(media_revision(conn,&id)?,0);
                    assert_eq!(repo::cache::total_cache_bytes(conn)?,100);
                }
            }
            let tx=conn.transaction()?;
            if raw_first {
                // Simulate a successful rematch of an ignored face after the JPEG arrives.
                let changes=tx.execute("INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
                  SELECT asset_id,asset_id,x,y,w,h,0.95,slot,'manual',ignored,1,1 FROM previous_face_choices WHERE asset_id=?1",[&id])?;
                assert_eq!(changes,1);
            }
            let get = ||repo::assets::get_asset_detail(&tx,&RbacScope::AdminAll,&id).map(|d|d.unwrap().summary);
            let cover = get()?;
            assert_eq!(cover.kind,AssetKind::RawJpgStack);
            assert_eq!(cover.thumb_rel_path,jpg.thumb_rel_path);
            assert_eq!((cover.width,cover.height,cover.capture_at_ms),(jpg.width,jpg.height,200));
            assert!(cover.is_favorite);
            raw.thumb_rel_path=Some(format!("th/{name}-changed-raw.webp"));
            raw.partial_blake3="raw-edit".into();
            let change=reconcile_scanned_file(&tx,&raw,Some(&stats))?;
            assert_eq!(change.obsolete_thumbnails,[raw.thumb_rel_path.unwrap()]);
            assert_eq!(ignored(&tx)?,1);
            assert_eq!(media_revision(&tx,&id)?,2);
            assert_eq!(get()?,cover);
            let hash=||tx.query_row("SELECT dhash64 FROM assets WHERE id=?1",[&id],|r|r.get::<_,i64>(0));
            assert_eq!(hash()?,42);
            jpg.partial_blake3="jpeg-edit".into();
            jpg.thumb_rel_path=Some(format!("th/{name}-portrait.webp"));
            jpg.width=Some(600);
            jpg.height=Some(800);
            jpg.photo_meta=None;
            jpg.capture_at_ms=310;
            jpg.dhash64=Some(43);
            let replaced=reconcile_scanned_file(&tx,&jpg,Some(&stats))?;
            assert_eq!(replaced.obsolete_thumbnails,[cover.thumb_rel_path.unwrap()]);
            assert_eq!(ignored(&tx)?,0);
            assert_eq!(media_revision(&tx,&id)?,3);
            let portrait=get()?;
            assert_eq!(portrait.thumb_rel_path,jpg.thumb_rel_path);
            assert_eq!((portrait.width,portrait.height,portrait.capture_at_ms),(Some(600),Some(800),310));
            assert_eq!(portrait.kind,AssetKind::RawJpgStack);
            assert!(portrait.is_favorite);
            assert_eq!(hash()?,43);
            tx.commit()?;
        }
        Ok(())
    }).await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicitly_rebuilding_a_raw_recovers_metadata_and_discards_only_superseded_pixels() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{rebuild_raw_preview,media_revision,reconcile_scanned_file};
        seed_folder(conn,"f1","Camera","/tmp/camera",false);
        let mut dng=make_still_ingest("f1","IMG1.DNG","dng",100,None,true);
        dng.thumb_ready=true;
        dng.dhash64=Some(1);
        let details=dng.photo_meta.take();
        let stats=repo::assets::ThumbStatsRow{avg_rgb:10,thumbhash:vec![2],sharpness:3.0};
        let tx=conn.transaction()?;
        let id=reconcile_scanned_file(&tx,&dng,Some(&stats))?.asset_id;
        tx.execute("INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
           VALUES(?1,?1,0.1,0.1,0.2,0.2,0.95,1,'manual',1,1,1)",[&id])?;
        let old=dng.thumb_rel_path.replace("th/refreshed.webp".into()).unwrap();
        dng.photo_meta=details;
        let change=rebuild_raw_preview(&tx,&dng,&stats)?;
        assert_eq!(change.asset_id,id);
        assert!(change.replaced);
        assert_eq!(change.obsolete_thumbnails,vec![old]);
        assert_eq!(media_revision(&tx,&id)?,1);
        let manual=|| tx.query_row("SELECT count(*) FROM faces WHERE asset_id=?1 AND ignored=1",[&id],|row|row.get::<_,i64>(0));
        assert_eq!(manual()?,1);
        let camera:String=tx.query_row("SELECT camera_model FROM deterministic_photo_meta WHERE asset_id=?1",[&id],|r|r.get(0))?;
        assert_eq!(camera,"iPhone 16 Pro");
        dng.dhash64=Some(99);
        dng.thumb_rel_path=Some("th/photo.webp".into());
        rebuild_raw_preview(&tx,&dng,&stats)?;
        assert_eq!(media_revision(&tx,&id)?,2);
        assert_eq!(manual()?,0);
        let saved:i64=tx.query_row("SELECT count(*) FROM previous_face_choices WHERE asset_id=?1 AND ignored=1",[&id],|r|r.get(0))?;
        assert_eq!(saved,1);
        let still=make_still_ingest("f1","IMG1.JPG","jpg",150,None,false);
        reconcile_scanned_file(&tx,&still,Some(&stats))?;
        assert!(rebuild_raw_preview(&tx,&dng,&stats).is_err());
        let (summary,_,_,_)=repo::assets::get_asset_with_files(&tx,&RbacScope::AdminAll,&id)?.unwrap();
        assert_eq!(summary.thumb_rel_path,still.thumb_rel_path);
        tx.commit()?;
        Ok(())
    }).await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_raw_fallback_cannot_change_the_companions_faces_or_browser_preview() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{get_folder_file_by_rel_path, mark_files_missing, reconcile_ingested_file, touch_unchanged_file};
        seed_folder(conn, "f1", "Photos", "/tmp/f1", false);
        let still=make_still_ingest("f1","camera.JPG","jpg",200,None,false);
        let mut raw=make_still_ingest("f1","camera.CR3","cr3",200,None,true);
        let id=reconcile_ingested_file(conn,&still)?;
        assert_eq!(reconcile_ingested_file(conn,&raw)?,id);
        conn.execute("INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
           VALUES(?1,?1,0.1,0.1,0.2,0.2,0.95,1,'manual',0,1,1)",[&id])?;
        let detail=|| repo::assets::get_asset_detail(conn,&RbacScope::AdminAll,&id).map(Option::unwrap);
        let crop=||repo::ai::get_face_with_asset_for_thumb(conn,&RbacScope::AdminAll,&id);
        let page=||repo::ai::analysis_page(conn,repo::ai::AnalysisQueue::Active,None,10);
        let before=detail()?;
        assert_eq!(before.summary.kind.display_file(&before.files).unwrap().rel_path,still.rel_path);
        assert_eq!(page()?.len(),1);
        assert!(crop()?.is_some());
        let recorded=get_folder_file_by_rel_path(conn,"f1",&still.rel_path)?.unwrap();
        mark_files_missing(conn,&[recorded.file_id],1000)?;
        let away=detail()?;
        assert!(away.summary.kind.display_file(&away.files).is_none());
        assert_eq!(away.summary.kind.temporary_raw(&away.files).unwrap().rel_path,raw.rel_path);
        assert_ne!(away.playback.preview_url,before.playback.preview_url);
        assert!(crop()?.is_none());
        assert!(page()?.is_empty());
        let missing=get_folder_file_by_rel_path(conn,"f1",&still.rel_path)?.unwrap();
        assert!(touch_unchanged_file(conn,&missing,200)?.is_some());
        assert_eq!(detail()?.playback.preview_url,before.playback.preview_url);
        mark_files_missing(conn,&[missing.file_id],1200)?;
        raw.partial_blake3="edit".into();
        assert_eq!(reconcile_ingested_file(conn,&raw)?,id);
        assert!(touch_unchanged_file(conn,&get_folder_file_by_rel_path(conn,"f1",&still.rel_path)?.unwrap(),200)?.is_some());
        assert_eq!(detail()?.summary.thumb_rel_path,still.thumb_rel_path);
        assert_eq!(page()?.len(),1);
        let source = crop()?.unwrap();
        assert_eq!(source.primary_rel_path, still.rel_path);
        assert!(source.media_revision > 0);
        assert_eq!(source.media_revision, repo::ingest::media_revision(conn, &id)?);
        Ok(())
    }).await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn expiring_one_half_of_a_pair_refreshes_only_a_new_display_source() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{
            cleanup_missing_with_changes, get_folder_file_by_rel_path, mark_files_missing,
            media_revision, reconcile_ingested_file, touch_unchanged_file,
        };
        seed_folder(conn, "f1", "Photos", "/tmp/f1", false);
        for (idx, live, lose_still) in [(1,false,true), (2,false,false), (3,true,true), (4,true,false)] {
            let name = format!("pair{idx}");
            let still = make_still_ingest("f1", &format!("{name}.JPG"), "jpg", 200, None, false);
            let other = if live {
                make_video_ingest("f1", &format!("{name}.MOV"), "mov", 220, 2100, None)
            } else {
                let mut raw=make_still_ingest("f1", &format!("{name}.CR3"), "cr3", 220, None, true);
                raw.thumb_rel_path=Some(format!("th/{name}-raw.webp"));
                raw.thumb_ready=true;
                raw.width=Some(720);
                raw.height=Some(480);
                raw
            };
            let id=reconcile_ingested_file(conn,&still)?;
            assert_eq!(id,reconcile_ingested_file(conn,&other)?);
            let (gone,left)=if lose_still {(&still,&other)} else {(&other,&still)};
            let revision = media_revision(conn,&id)?;
            let cache=LruCacheEntry {
                cache_key: format!("preview_2048:{id}"), asset_id: Some(id.clone()),
                kind: CacheEntryKind::Preview2048, rel_path: format!("previews/{id}.webp"),
                size_bytes: 1024, last_accessed_ms: 2, created_at_ms: 1,
            };
            repo::cache::upsert_cache_entry(conn,&cache)?;
            conn.execute("UPDATE assets SET is_favorite=1 WHERE id=?1",[&id])?;
            conn.execute("INSERT INTO faces(id,asset_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,vector_id,assigned_by,ignored,created_at_ms,updated_at_ms)
               VALUES(?1,?1,0.1,0.1,0.2,0.2,0.95,?2,'manual',1,1,1)",params![id,idx])?;
            let missing=get_folder_file_by_rel_path(conn,"f1",&gone.rel_path)?.unwrap();
            mark_files_missing(conn,&[missing.file_id],1000)?;
            assert_eq!(cleanup_missing_with_changes(conn,"f1",999,None,1200)?.removed,0);
            let load=|cx:&Connection|repo::assets::get_asset_detail(cx,&RbacScope::AdminAll,&id).map(|a|a.unwrap().summary);
            let file=|cx:&Connection|get_folder_file_by_rel_path(cx,"f1",&left.rel_path).map(|a|a.unwrap());
            let before=file(conn)?;
            for commit in [false,true] {
                assert_eq!(repo::cache::total_cache_bytes(conn)?,1024);
                assert_eq!(media_revision(conn,&id)?,revision);
                assert_eq!(file(conn)?,before);
                let tx=conn.transaction()?;
                let cleanup=cleanup_missing_with_changes(&tx,"f1",1000,None,1500)?;
                assert_eq!(cleanup.removed,1);
                assert_eq!(cleanup.obsolete_cache.len(),1);
                assert_eq!(cleanup.obsolete_cache[0].cache_key,cache.cache_key);
                assert_eq!(repo::cache::total_cache_bytes(&tx)?,0);
                assert_eq!(media_revision(&tx,&id)?,revision+1);
                let kept=file(&tx)?;
                assert_eq!(kept.asset_id,id);
                assert_eq!(kept.file_role,"primary");
                assert_eq!(kept.rescan_required,lose_still);
                let summary=load(&tx)?;
                assert!(summary.is_favorite);
                assert_eq!(summary.kind,if live && lose_still {AssetKind::Video} else {AssetKind::Photo});
                assert_eq!(summary.duration_ms,left.duration_ms);
                let ignored:i64=tx.query_row("SELECT COUNT(*) FROM faces WHERE asset_id=?1 AND ignored=1",[&id],|r|r.get(0))?;
                assert_eq!(ignored,i64::from(!lose_still));
                if lose_still {
                    assert_eq!(cleanup.new_sources,std::slice::from_ref(&id));
                    assert_eq!(cleanup.obsolete_thumbnails,[still.thumb_rel_path.clone().unwrap()]);
                    assert_eq!(cleanup.refresh["f1"].as_slice(),std::slice::from_ref(&left.rel_path));
                    assert!(!summary.thumb_ready);
                    assert!(summary.thumb_rel_path.is_none());
                    assert!(summary.width.is_none());
                    assert_eq!(summary.capture_at_ms,220);
                    assert!(touch_unchanged_file(&tx,&before,250)?.is_none());
                    let choices:i64=tx.query_row("SELECT COUNT(*) FROM previous_face_choices WHERE asset_id=?1 AND ignored=1",[&id],|r|r.get(0))?;
                    assert_eq!(choices,1);
                    assert_eq!(reconcile_ingested_file(&tx,left)?,id);
                    assert!(!file(&tx)?.rescan_required);
                } else {
                    assert!(cleanup.obsolete_thumbnails.is_empty());
                    assert!(cleanup.new_sources.is_empty() && cleanup.refresh.is_empty());
                }
                assert_eq!(load(&tx)?.thumb_rel_path,left.thumb_rel_path);
                assert_eq!(load(&tx)?.width,left.width);
                assert_eq!(load(&tx)?.capture_at_ms,left.capture_at_ms);
                if commit {tx.commit()?;}
            }
        }
        Ok(())
    }).await.unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn scan_commits_only_adopted_previews_and_detaches_old_cache_with_the_edit() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::reconcile_scanned_file;
        seed_folder(conn, "f1", "Photos", "/tmp/f1", false);
        let mut photo =
            make_still_ingest("f1", "a.jpg", "jpg", 1_700_000_000_000, Some("pair"), false);
        let movie = make_video_ingest(
            "f1",
            "a.mov",
            "mov",
            photo.capture_at_ms,
            1800,
            Some("pair"),
        );
        let mut stats = repo::assets::ThumbStatsRow {
            avg_rgb: 10,
            thumbhash: vec![3, 4],
            sharpness: 50.0,
        };
        let tx = conn.transaction()?;
        let new = reconcile_scanned_file(&tx, &photo, Some(&stats))?;
        assert!(new.obsolete_thumbnails.is_empty());
        assert!(!new.replaced);
        let id = new.asset_id;
        stats.avg_rgb = 11;
        let paired = reconcile_scanned_file(&tx, &movie, Some(&stats))?;
        assert_eq!(paired.asset_id, id);
        assert_eq!(paired.obsolete_thumbnails, ["th/a-vid.webp"]);
        assert_eq!(
            tx.query_row("SELECT avg_rgb FROM assets WHERE id=?1", [&id], |row| row
                .get::<_, i64>(
                0
            ))?,
            10
        );
        let cache = LruCacheEntry {
            cache_key: format!("preview_2048:{id}"),
            asset_id: Some(id.clone()),
            kind: CacheEntryKind::Preview2048,
            rel_path: "previews/a.webp".into(),
            size_bytes: 1234,
            last_accessed_ms: 2,
            created_at_ms: 1,
        };
        repo::cache::upsert_cache_entry(&tx, &cache)?;
        tx.commit()?;

        photo.thumb_rel_path = Some("th/new.webp".into());
        photo.partial_blake3 = "edited".into();
        photo.photo_meta = None;
        for commit in [false, true] {
            let tx = conn.transaction()?;
            let change = reconcile_scanned_file(&tx, &photo, Some(&stats))?;
            assert!(change.replaced);
            assert_eq!(change.obsolete_thumbnails, ["th/a.webp"]);
            assert_eq!(change.obsolete_cache.len(), 1);
            assert_eq!(change.obsolete_cache[0].cache_key, cache.cache_key);
            assert_eq!(repo::cache::total_cache_bytes(&tx)?, 0);
            if commit {
                tx.commit()?;
            } else {
                tx.rollback()?;
            }
            let detail = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?.unwrap();
            assert_eq!(detail.summary.kind, AssetKind::LivePhoto);
            assert_eq!(detail.summary.duration_ms, Some(1800));
            let suffix = if commit { "?rev=1" } else { "" };
            assert_eq!(
                detail.playback.preview_url,
                format!("/api/media/{id}/preview{suffix}")
            );
            assert_eq!(
                detail.playback.original_url,
                format!("/api/media/{id}/original{suffix}")
            );
            assert_eq!(
                detail.playback.live_video_url,
                Some(format!("/api/media/{id}/live-video{suffix}"))
            );
            let color: i64 =
                conn.query_row("SELECT avg_rgb FROM assets WHERE id=?1", [&id], |row| {
                    row.get(0)
                })?;
            assert_eq!(color, if commit { 11 } else { 10 });
            assert_eq!(
                repo::cache::total_cache_bytes(conn)?,
                if commit { 0 } else { 1234 }
            );
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn replacement_drops_obsolete_embedded_metadata_but_keeps_user_edits() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::reconcile_ingested_file;
        seed_folder(conn, "f1", "Folder1", "/tmp/f1", false);
        let mut data = make_still_ingest("f1", "trip.jpg", "jpg", 1000, None, false);
        let meta = data.photo_meta.as_mut().unwrap();
        meta.gps_lat = Some(-12.5);
        meta.gps_lon = Some(40.25);
        data.embedded_video_offset = Some(3072);
        data.embedded_video_length = Some(1024);
        data.duration_ms = Some(3000);
        data.dhash64 = Some(3);
        data.capture_tz_offset_m = Some(90);
        let id = reconcile_ingested_file(conn, &data)?;
        let mapped = || {
            conn.query_row(
                "SELECT COUNT(*) FROM asset_geo_index WHERE asset_id=?1",
                [&id],
                |r| r.get::<_, i64>(0),
            )
        };
        assert_eq!(mapped()?, 1);
        conn.execute(
            "INSERT INTO user_overrides (asset_id,title,rating,updated_at_ms)
             VALUES (?1,'Keepsake',4,2)",
            [&id],
        )?;
        conn.execute(
            "UPDATE assets SET is_favorite=1,sharpness=40,avg_rgb=1,thumbhash=x'11' WHERE id=?1",
            [&id],
        )?;

        data.partial_blake3 = "replacement".into();
        data.photo_meta = None;
        data.embedded_video_offset = None;
        data.embedded_video_length = None;
        data.duration_ms = None;
        data.capture_at_ms = 2000;
        data.mtime_ms = 2000;
        data.capture_tz_offset_m = None;
        data.width = None;
        data.height = None;
        data.thumb_ready = false;
        data.thumb_rel_path = None;
        data.dhash64 = None;
        assert_eq!(reconcile_ingested_file(conn, &data)?, id);
        let summary = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?
            .unwrap()
            .summary;
        assert!(summary.is_favorite);
        assert_eq!(summary.title.as_deref(), Some("Keepsake"));
        assert_eq!(summary.rating, Some(4));
        assert_eq!(summary.kind, AssetKind::Photo);
        assert_eq!(summary.duration_ms, None);
        assert_eq!(summary.capture_at_ms, 2000);
        assert_eq!(summary.camera_model, None);
        assert_eq!((summary.gps_lat, summary.gps_lon), (None, None));
        assert_eq!(mapped()?, 0);
        let cleared = conn.query_row(
            "SELECT sharpness IS NULL AND avg_rgb IS NULL AND thumbhash IS NULL
             AND dhash64 IS NULL AND width IS NULL AND height IS NULL
             AND aspect_ratio IS NULL AND capture_tz_offset_m IS NULL FROM assets WHERE id=?1",
            [&id],
            |r| r.get::<_, bool>(0),
        )?;
        assert!(cleared);

        conn.execute(
            "UPDATE user_overrides SET gps_lat=55.75,gps_lon=2.5,capture_at_ms=1234
             WHERE asset_id=?1",
            [&id],
        )?;
        data.partial_blake3 = "third".into();
        data.capture_at_ms = 3000;
        data.mtime_ms = 3000;
        assert_eq!(reconcile_ingested_file(conn, &data)?, id);
        let summary = repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?
            .unwrap()
            .summary;
        assert_eq!(summary.capture_at_ms, 1234);
        assert_eq!((summary.gps_lat, summary.gps_lon), (Some(55.75), Some(2.5)));
        assert_eq!(mapped()?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn moving_pairs_across_watched_roots_never_repoints_an_unmoved_original() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::{
            file_moves::{move_file, PartnerMove},
            ingest::{get_folder_file_by_rel_path, mark_files_missing, reconcile_ingested_file},
        };
        seed_folder(conn, "f1", "Photos", "/one", false);
        seed_folder(conn, "f2", "Other", "/two", false);
        for live in [false, true] {
            for (n, move_still, move_both) in [
                (0, false, false),
                (1, true, false),
                (2, false, true),
                (3, true, true),
            ] {
                let name = format!("m{live}{n}");
                let still =
                    make_still_ingest("f1", &format!("{name}.JPG"), "jpg", 200, None, false);
                let other = if live {
                    make_video_ingest("f1", &format!("{name}.MOV"), "mov", 220, 2100, None)
                } else {
                    make_still_ingest("f1", &format!("{name}.CR3"), "cr3", 220, None, true)
                };
                let id = reconcile_ingested_file(conn, &still)?;
                assert_eq!(id, reconcile_ingested_file(conn, &other)?);
                repo::assets::set_asset_favorite(conn, &RbacScope::AdminAll, &id, true)?;
                let (moved, peer) = if move_still {
                    (&still, &other)
                } else {
                    (&other, &still)
                };
                let entry = get_folder_file_by_rel_path(conn, "f1", &moved.rel_path)?.unwrap();
                mark_files_missing(conn, std::slice::from_ref(&entry.file_id), 1000)?;
                let detail =
                    repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?.unwrap();
                let file = detail
                    .files
                    .into_iter()
                    .find(|f| f.id != entry.file_id)
                    .unwrap();
                let partner = move_both.then(|| PartnerMove {
                    file,
                    path: peer.rel_path.clone(),
                    mtime_ms: 220,
                });
                let result = move_file(
                    conn,
                    &entry.file_id,
                    "f2",
                    &moved.rel_path,
                    200,
                    1010,
                    partner.as_ref(),
                )?;
                let after =
                    repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &id)?.unwrap();
                assert!(after.summary.is_favorite);
                assert_eq!(
                    after.summary.folder_id,
                    if move_both || move_still { "f2" } else { "f1" }
                );
                assert_eq!(after.files.len(), if move_both { 2 } else { 1 });
                assert_eq!(after.summary.thumb_rel_path, still.thumb_rel_path);
                assert!(after
                    .files
                    .iter()
                    .all(|f| f.folder_id == after.summary.folder_id && !f.is_missing));
                let file = get_folder_file_by_rel_path(conn, "f2", &moved.rel_path)?.unwrap();
                assert_eq!(file.asset_id, result.asset_id);
                if move_both {
                    assert_eq!(result.asset_id, id);
                    assert!(result.refresh.is_empty());
                    assert_eq!(
                        after.summary.kind,
                        if live {
                            AssetKind::LivePhoto
                        } else {
                            AssetKind::RawJpgStack
                        }
                    );
                } else {
                    let root = if move_still { "f1" } else { "f2" };
                    let extra = get_folder_file_by_rel_path(conn, root, &other.rel_path)?.unwrap();
                    assert_ne!(extra.asset_id, id);
                    assert_eq!(extra.file_role, "primary");
                    assert!(extra.rescan_required);
                    assert_eq!(
                        result.refresh[root].as_slice(),
                        std::slice::from_ref(&other.rel_path)
                    );
                    let separate = repo::assets::get_asset_detail(
                        conn,
                        &RbacScope::AdminAll,
                        &extra.asset_id,
                    )?
                    .unwrap();
                    assert_eq!(
                        separate.summary.kind,
                        if live {
                            AssetKind::Video
                        } else {
                            AssetKind::Photo
                        }
                    );
                    assert_eq!(separate.summary.duration_ms, other.duration_ms);
                    assert!(after.summary.duration_ms.is_none());
                    assert_eq!(after.summary.kind, AssetKind::Photo);
                }
            }
        }
        Ok(())
    })
    .await
    .unwrap();
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn cross_folder_move_relinks_and_recent_missing_files_survive_cleanup() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).expect("open db");

    db.write(|conn| {
        seed_folder(conn, "f1", "Folder1", "/tmp/f1", false);
        seed_folder(conn, "f2", "Folder2", "/tmp/f2", false);
        seed_folder(conn, "f3", "Folder3", "/tmp/f3", false);

        let mut data =
            make_still_ingest("f1", "a/moved.jpg", "jpg", 1_700_000_000_000, None, false);
        data.partial_blake3 = "hash-moved".to_string();
        data.file_size = 1234;
        let asset_id = repo::ingest::reconcile_ingested_file(conn, &data)?;
        let file_id = repo::ingest::list_folder_file_index(conn, "f1")?
            .get("a/moved.jpg")
            .expect("indexed")
            .file_id
            .clone();
        repo::ingest::mark_files_missing(conn, std::slice::from_ref(&file_id), 5_000)?;

        // The source folder's scan runs first: a file missing only since this scan is kept.
        repo::ingest::cleanup_missing_files_before(conn, "f1", 4_999, 6_000)?;
        assert!(repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &asset_id)?.is_some());

        // The destination folder finds it across folders, but not out of an offline folder.
        let found =
            repo::ingest::find_missing_by_fingerprint(conn, "f2", "hash-moved", 1234, None, 0)?
                .expect("found in another online folder");
        assert_eq!(found.file_id, file_id);
        repo::folders::set_folder_offline(conn, "f1", true, 7_000)?;
        assert!(repo::ingest::find_missing_by_fingerprint(
            conn,
            "f2",
            "hash-moved",
            1234,
            None,
            0
        )?
        .is_none());
        repo::folders::set_folder_offline(conn, "f1", false, 7_000)?;

        assert_eq!(
            repo::ingest::relink_moved_file(conn, &file_id, "f2", "b/moved.jpg", 8_000, 8_000)?,
            asset_id
        );

        // A file missing for longer than the grace period is removed with its photo.
        let mut gone = make_still_ingest("f3", "gone.jpg", "jpg", 1_700_000_000_000, None, false);
        gone.partial_blake3 = "hash-gone".to_string();
        let gone_id = repo::ingest::reconcile_ingested_file(conn, &gone)?;
        let gone_file = repo::ingest::list_folder_file_index(conn, "f3")?
            .get("gone.jpg")
            .expect("indexed")
            .file_id
            .clone();
        // Two recently missing files: only the one named is removed early (a different file
        // was saved at its path).
        let mut other = make_still_ingest("f3", "other.jpg", "jpg", 1_700_000_100_000, None, false);
        other.partial_blake3 = "hash-other".to_string();
        let other_id = repo::ingest::reconcile_ingested_file(conn, &other)?;
        let other_file = repo::ingest::list_folder_file_index(conn, "f3")?
            .get("other.jpg")
            .expect("indexed")
            .file_id
            .clone();
        repo::ingest::mark_files_missing(conn, &[gone_file.clone(), other_file], 5_000)?;
        repo::ingest::cleanup_missing_files_matching(
            conn,
            "f3",
            i64::MAX,
            Some(&gone_file),
            6_000,
        )?;
        assert!(repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &gone_id)?.is_none());
        assert!(repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &other_id)?.is_some());
        repo::ingest::cleanup_missing_files_before(conn, "f3", 5_000, 9_000)?;
        assert!(repo::assets::get_asset_detail(conn, &RbacScope::AdminAll, &other_id)?.is_none());
        Ok(())
    })
    .await
    .expect("cross-folder relink test");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn local_capture_offset_backfill_runs_once() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).expect("open db");

    db.write(|conn| {
        seed_folder(conn, "f1", "Folder1", "/tmp/f1", false);
        // Zone-less EXIF stored as if the wall clock were UTC.
        let naive_wall = 1_700_000_000_000;
        let exif_id = repo::ingest::reconcile_ingested_file(
            conn,
            &make_still_ingest("f1", "exif.jpg", "jpg", naive_wall, None, false),
        )?;
        // File-time fallback: a true instant, no photo date.
        let mut mtime_only = make_still_ingest("f1", "plain.jpg", "jpg", naive_wall, None, false);
        mtime_only.photo_meta = None;
        let mtime_id = repo::ingest::reconcile_ingested_file(conn, &mtime_only)?;

        // Pretend the computer is at UTC+7.
        let naive_to_utc = |ms: i64| (ms - 7 * 3_600_000, 420);
        // Interrupted after one chunk of one row: the next start begins again from the start,
        // and the row already converted is not converted twice.
        let first =
            repo::stacks::backfill_local_capture_offsets_chunk(conn, "", 1, naive_to_utc, |_| 420)?
                .expect("one chunk");
        assert_eq!(first.1, 1);
        assert!(!repo::stacks::local_capture_offsets_backfilled(conn)?);
        let n = repo::stacks::backfill_local_capture_offsets(conn, naive_to_utc, |_| 420)?;
        assert_eq!(n, 1);
        assert!(repo::stacks::local_capture_offsets_backfilled(conn)?);
        let read = |id: &str| -> rusqlite::Result<(i64, Option<i64>)> {
            conn.query_row(
                "SELECT capture_at_ms, capture_tz_offset_m FROM assets WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        };
        assert_eq!(read(&exif_id)?, (naive_wall - 7 * 3_600_000, Some(420)));
        assert_eq!(read(&mtime_id)?, (naive_wall, Some(420)));
        let taken: i64 = conn.query_row(
            "SELECT taken_at_ms FROM deterministic_photo_meta WHERE asset_id = ?1",
            params![exif_id],
            |r| r.get(0),
        )?;
        assert_eq!(taken, naive_wall - 7 * 3_600_000);

        // Second run is a no-op.
        assert_eq!(
            repo::stacks::backfill_local_capture_offsets(conn, naive_to_utc, |_| 420)?,
            0
        );
        assert_eq!(read(&exif_id)?, (naive_wall - 7 * 3_600_000, Some(420)));
        Ok(())
    })
    .await
    .expect("backfill test");

    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn backfill_batches_keep_the_companion_and_ignore_late_or_missing_files() {
    let tmp = TempDir::new();
    let db = DbHandle::open(tmp.path().join("library.db")).unwrap();
    db.write(|conn| {
        use repo::ingest::{mark_files_missing, reconcile_ingested_file};
        use repo::stacks::{
            apply_backfill_page, backfill_end, backfill_page, reconcile_all_stacks,
            stack_rules_outdated, BackfillUpdateRow,
        };
        seed_folder(conn, "f1", "Photos", "/tmp/f1", false);
        let still = make_still_ingest("f1", "camera.JPG", "jpg", 200, None, false);
        let raw = make_still_ingest("f1", "camera.CR3", "cr3", 500, None, true);
        let id = reconcile_ingested_file(conn, &still)?;
        assert_eq!(reconcile_ingested_file(conn, &raw)?, id);
        let end = backfill_end(conn)?;
        let next = |force| backfill_page(conn, force, i64::MIN, end, 1);
        let original = next(false)?.pop().unwrap();
        assert_eq!(original.rel_path, "camera.JPG");
        assert_eq!(next(true)?[0].file_id, original.file_id);
        let update = BackfillUpdateRow {
            asset_id: id.clone(),
            file_id: original.file_id,
            media_revision: original.media_revision,
            taken_at_ms: Some(42),
            taken_at_has_subsec: true,
            tz_offset_m: Some(-360),
            software: Some("edited".into()),
            exif_modified_at_ms: Some(42),
            dhash64: Some(999),
        };
        let apply = |u: &BackfillUpdateRow| apply_backfill_page(conn, std::slice::from_ref(u));
        reconcile_all_stacks(conn)?;
        assert!(!stack_rules_outdated(conn)?);
        assert_eq!(apply(&update)?, 1);
        assert!(stack_rules_outdated(conn)?);
        reconcile_all_stacks(conn)?;
        assert_eq!(apply(&update)?, 0);
        assert!(!stack_rules_outdated(conn)?);
        assert!(next(false)?.is_empty());
        let mut edited = still.clone();
        edited.capture_at_ms = 2000;
        edited.photo_meta.as_mut().unwrap().taken_at_ms = Some(2000);
        edited.partial_blake3 = "changed".into();
        edited.dhash64 = Some(121);
        assert_eq!(reconcile_ingested_file(conn, &edited)?, id);
        let current = next(true)?.pop().unwrap();
        assert_ne!(current.media_revision, update.media_revision);
        assert_eq!(apply(&update)?, 0);
        let fresh = BackfillUpdateRow {
            media_revision: current.media_revision,
            file_id: current.file_id.clone(),
            ..update
        };
        conn.execute("UPDATE folders SET is_offline=1 WHERE id='f1'", [])?;
        assert!(next(true)?.is_empty());
        assert_eq!(apply(&fresh)?, 0);
        conn.execute("UPDATE folders SET is_offline=0 WHERE id='f1'", [])?;
        let extra = make_still_ingest("f1", "another.JPG", "jpg", 9000, None, false);
        let new_id = reconcile_ingested_file(conn, &extra)?;
        assert!(backfill_page(conn, true, current.rowid, end, 1)?.is_empty());
        assert_eq!(
            backfill_page(conn, true, current.rowid, backfill_end(conn)?, 1)?[0].asset_id,
            new_id
        );
        mark_files_missing(conn, &[current.file_id], 3000)?;
        assert!(next(true)?.is_empty());
        assert_eq!(apply(&fresh)?, 0);
        let saved: (i64, i64, i64) = conn.query_row(
            "SELECT a.capture_at_ms,a.dhash64,p.taken_at_ms
            FROM assets a JOIN deterministic_photo_meta p ON p.asset_id=a.id WHERE a.id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(saved, (2000, 121, 2000));
        Ok(())
    })
    .await
    .unwrap();
}
