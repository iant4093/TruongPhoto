use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{header, Method, Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tower::ServiceExt;
use truongphoto_ai::{
    AiPipeline, ChatRouterBackend, ChatTurnInput, ClassicChatRouter, RerankCandidate, RerankResult,
};
use truongphoto_core::{
    ChatTier, PowerState, RouterPlan, ServerConfig, StoragePaths, WsServerEvent,
};
use truongphoto_db::{rusqlite::params, DbHandle};
use truongphoto_media::video::video_capabilities;
use truongphoto_server::{
    ai::worker::process_stage2_batch, auth, build_router, mdns::MdnsHandle, state::AppState,
};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("tp-p3-server-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestHarness {
    _tmp: TempDir,
    db: DbHandle,
    state: Arc<AppState>,
    router: Router,
    thumbs_dir: PathBuf,
    cache_dir: PathBuf,
    uploads_dir: PathBuf,
    maps_dir: PathBuf,
}

impl TestHarness {
    fn new_deterministic() -> Self {
        Self::with_pipeline(AiPipeline::deterministic_test())
    }

    fn with_pipeline(pipeline: AiPipeline) -> Self {
        let tmp = TempDir::new().expect("create temp dir");
        let mut config = ServerConfig::from_data_dir(tmp.path().to_path_buf());
        config.mdns_enabled = false;

        let default_paths = StoragePaths::from_data_dir(config.data_dir.clone());
        default_paths.ensure_dirs().expect("ensure dirs");

        let db = DbHandle::open(&config.db_path).expect("open test db");
        let gate_key = auth::generate_process_key().expect("gate key");
        let (ws_tx, _) = tokio::sync::broadcast::channel::<WsServerEvent>(256);
        let (_power_tx, power_rx) = watch::channel(PowerState::default());
        let mdns = MdnsHandle::start(config.mdns_hostname.clone(), 38420, false);
        let hardware = truongphoto_ai::hardware::detect_hardware_info();
        let shutdown_token = tokio_util::sync::CancellationToken::new();

        let state = Arc::new(
            AppState::new(
                db.clone(),
                config,
                gate_key,
                ws_tx,
                power_rx,
                mdns,
                hardware,
                38420,
                shutdown_token,
            )
            .with_ai_pipeline(pipeline),
        );
        let router = build_router(state.clone());

        Self {
            thumbs_dir: tmp.path().join("thumbnails"),
            cache_dir: tmp.path().join("cache"),
            uploads_dir: tmp.path().join("uploads"),
            maps_dir: tmp.path().join("data").join("maps"),
            _tmp: tmp,
            db,
            state,
            router,
        }
    }

    fn loopback() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235)
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("oneshot request");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, headers, json)
    }

    async fn send_raw(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("oneshot request");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    fn req_json(method: Method, uri: &str, cookies: &[&str], body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if !cookies.is_empty() {
            builder = builder.header(header::COOKIE, cookies.join("; "));
        }
        let body = match body {
            Some(v) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let mut req = builder.body(body).expect("build request");
        req.extensions_mut().insert(ConnectInfo(Self::loopback()));
        req
    }

    fn req_range(uri: &str, cookies: &[&str], range_val: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method(Method::GET).uri(uri);
        if !cookies.is_empty() {
            builder = builder.header(header::COOKIE, cookies.join("; "));
        }
        if let Some(r) = range_val {
            builder = builder.header(header::RANGE, r);
        }
        let mut req = builder.body(Body::empty()).expect("build range request");
        req.extensions_mut().insert(ConnectInfo(Self::loopback()));
        req
    }

    async fn initialize_admin(&self) -> (String, String) {
        let req = Self::req_json(
            Method::POST,
            "/api/setup/initialize",
            &[],
            Some(json!({
                "admin_username": "admin",
                "admin_display_name": "Admin",
                "admin_profile_pin": "1234",
                "server_pin": "123456",
                "managed_uploads_dir": self.uploads_dir.to_string_lossy(),
                "thumbnails_dir": self.thumbs_dir.to_string_lossy(),
                "cache_dir": self.cache_dir.to_string_lossy(),
                "backup_dir": self._tmp.path().join("backups").to_string_lossy(),
                "initial_folder_path": null,
                "initial_folder_name": null
            })),
        );
        let (status, headers, body) = self.send(req).await;
        assert_eq!(status, StatusCode::CREATED, "setup init failed: {body}");
        let cookie = extract_cookie_pair(&headers, "tp_session").expect("tp_session cookie");
        let id = body["user"]["id"].as_str().unwrap().to_string();
        (id, cookie)
    }

    async fn create_user_and_login(
        &self,
        admin_cookie: &str,
        username: &str,
        role: &str,
        allowed_folder_ids: &[&str],
    ) -> String {
        let (status, _, body) = self
            .send(Self::req_json(
                Method::POST,
                "/api/admin/users",
                &[admin_cookie],
                Some(json!({
                    "username": username,
                    "display_name": username,
                    "role": role,
                    "profile_pin": "2222",
                    "allowed_folder_ids": allowed_folder_ids
                })),
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create user failed: {body}");
        let user_id = body["user"]["id"].as_str().unwrap().to_string();

        let (status, headers, login_body) = self
            .send(Self::req_json(
                Method::POST,
                "/api/auth/login",
                &[],
                Some(json!({
                    "user_id": user_id,
                    "profile_pin": "2222",
                    "server_pin": "123456"
                })),
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "login failed: {login_body}");
        extract_cookie_pair(&headers, "tp_session").expect("user session cookie")
    }

    async fn create_folder(&self, admin_cookie: &str, name: &str, root_path: &Path) -> String {
        std::fs::create_dir_all(root_path).expect("create folder dir");
        let (status, _, body) = self
            .send(Self::req_json(
                Method::POST,
                "/api/folders",
                &[admin_cookie],
                Some(json!({
                    "name": name,
                    "root_path": root_path.to_string_lossy()
                })),
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create folder failed: {body}");
        body["folder"]["id"].as_str().unwrap().to_string()
    }

    async fn scan_folder_and_wait(&self, admin_cookie: &str, folder_id: &str) {
        let (status, _, body) = self
            .send(Self::req_json(
                Method::POST,
                &format!("/api/folders/{folder_id}/scan"),
                &[admin_cookie],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "scan folder failed: {body}");
        let job_id = body["job_id"].as_i64().expect("job_id");
        self.wait_for_job_completed(job_id).await;
    }

    async fn wait_for_job_completed(&self, job_id: i64) {
        for _ in 0..200 {
            let status: Option<(String, Option<String>)> = self
                .db
                .read(move |conn| {
                    let mut stmt =
                        conn.prepare("SELECT status, error_message FROM jobs WHERE id = ?1")?;
                    let mut rows = stmt.query(params![job_id])?;
                    if let Some(row) = rows.next()? {
                        Ok(Some((row.get(0)?, row.get(1)?)))
                    } else {
                        Ok(None)
                    }
                })
                .await
                .expect("query job status");
            match status.as_ref().map(|(s, _)| s.as_str()) {
                Some("completed") => return,
                Some("failed") => panic!("job {job_id} failed: {:?}", status.and_then(|(_, e)| e)),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        panic!("timed out waiting for job {job_id} to complete");
    }

    async fn drain_stage2(&self) {
        for _ in 0..20 {
            let processed = process_stage2_batch(&self.state, 50)
                .await
                .expect("process stage2 batch");
            if processed == 0 {
                break;
            }
        }
    }
}

fn extract_cookie_pair(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let raw = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|s| s.starts_with(&format!("{name}=")))?;
    let pair = raw.split(';').next()?.trim();
    if pair.ends_with('=') {
        None
    } else {
        Some(pair.to_string())
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
}

fn encode_rgb_png(width: u32, height: u32, rgb_rows: &[u8]) -> Vec<u8> {
    let row_len = (width as usize) * 3;
    let mut raw = Vec::with_capacity((row_len + 1) * (height as usize));
    for y in 0..(height as usize) {
        raw.push(0);
        raw.extend_from_slice(&rgb_rows[y * row_len..(y + 1) * row_len]);
    }

    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let is_last = offset + chunk_len == raw.len();
        zlib.push(u8::from(is_last));
        let len_u16 = chunk_len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8);
    ihdr.push(2);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_solid_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
    let mut buf = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for _ in 0..(width * height) {
        buf.extend_from_slice(&rgb);
    }
    std::fs::write(path, encode_rgb_png(width, height, &buf)).expect("write png");
}

fn write_two_scene_video_mp4(path: &Path) {
    let ffmpeg = video_capabilities()
        .ffmpeg_path
        .as_deref()
        .expect("ffmpeg must be installed for phase3 video chat test");
    let filter = "color=c=#143cdc:s=160x120:d=6:r=10[c0];color=c=#f05a28:s=160x120:d=6:r=10[c1];[c0][c1]concat=n=2:v=1:a=0[v]";
    let out = Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-filter_complex",
            filter,
            "-map",
            "[v]",
            "-c:v",
            video_capabilities().software_h264_encoder.as_str(),
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg for multi-scene video");
    assert!(
        out.status.success() && path.is_file(),
        "ffmpeg failed to generate multi-scene video: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Custom test chat router that forces an unmatched person name into `RouterPlan.person_names`
/// whenever the prompt contains `"force_admin_person"` to verify server-side sentinel protection.
struct SentinelPersonTestRouter(ClassicChatRouter);

impl ChatRouterBackend for SentinelPersonTestRouter {
    fn route_turn(
        &self,
        tier: ChatTier,
        input: &ChatTurnInput,
    ) -> Result<RouterPlan, truongphoto_ai::AiError> {
        let mut plan = self.0.route_turn(tier, input)?;
        if input.user_message.contains("force_admin_person") {
            plan.person_names = vec!["SecretAdminPerson".to_string()];
            plan.semantic_query = None;
        }
        Ok(plan)
    }

    fn rerank_thumbnails(
        &self,
        _tier: ChatTier,
        _user_message: &str,
        _candidates: &[RerankCandidate],
    ) -> Result<Option<RerankResult>, truongphoto_ai::AiError> {
        Ok(None)
    }

    fn evict_idle(&self, _max_idle: Duration) -> usize {
        0
    }

    fn is_loaded(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn multi_turn_chat_rbac_and_session_isolation() {
    let app = TestHarness::new_deterministic();
    let (_admin_id, admin_cookie) = app.initialize_admin().await;

    let folder_a_dir = app._tmp.path().join("chat_folder_a");
    let folder_b_dir = app._tmp.path().join("chat_folder_b");
    let folder_a_id = app
        .create_folder(&admin_cookie, "Folder A", &folder_a_dir)
        .await;
    let folder_b_id = app
        .create_folder(&admin_cookie, "Folder B", &folder_b_dir)
        .await;

    let viewer_cookie = app
        .create_user_and_login(&admin_cookie, "viewer_chat", "viewer", &[&folder_a_id])
        .await;

    // Folder A: sunset photo + multi-scene sunset video
    write_solid_png(&folder_a_dir.join("sunset_a.png"), 96, 96, [240, 90, 40]);
    write_two_scene_video_mp4(&folder_a_dir.join("sunset_video_a.mp4"));

    // Folder B: sunset photo + three blue-signature faces for an Admin-only person "SecretBob"
    write_solid_png(&folder_b_dir.join("sunset_b.png"), 96, 96, [242, 92, 42]);
    write_solid_png(&folder_b_dir.join("bob_b1.png"), 96, 96, [30, 80, 230]);
    write_solid_png(&folder_b_dir.join("bob_b2.png"), 96, 96, [32, 82, 232]);
    write_solid_png(&folder_b_dir.join("bob_b3.png"), 96, 96, [34, 84, 234]);

    app.scan_folder_and_wait(&admin_cookie, &folder_a_id).await;
    app.scan_folder_and_wait(&admin_cookie, &folder_b_id).await;
    app.drain_stage2().await;

    // Cluster faces and name the Folder B person "SecretBob" (never visible to Viewer)
    let (status, _, cluster_body) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/people/cluster",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "cluster: {cluster_body}");

    let (status, _, admin_people) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/people",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let people_arr = admin_people["items"].as_array().unwrap();
    let (status, _, viewer_people) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/people",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let viewer_pids: Vec<&str> = viewer_people["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();

    let bob_person = people_arr
        .iter()
        .find(|p| !viewer_pids.contains(&p["id"].as_str().unwrap()))
        .expect("admin-only person in Folder B");
    let bob_id = bob_person["id"].as_str().unwrap();

    let (status, _, renamed) = app
        .send(TestHarness::req_json(
            Method::PATCH,
            &format!("/api/people/{bob_id}"),
            &[&admin_cookie],
            Some(json!({ "name": "SecretBob" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "rename SecretBob: {renamed}");

    // 1. Admin creates a session and searches across Folder A + Folder B
    let (status, _, admin_sess_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&admin_cookie],
            Some(json!({ "title": "Admin Sunset" })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_sid = admin_sess_resp["session"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _, admin_turn) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{admin_sid}/messages"),
            &[&admin_cookie],
            Some(json!({ "content": "sunset" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "admin turn: {admin_turn}");
    let admin_hits = admin_turn["hits"].as_array().unwrap();
    assert!(
        admin_hits
            .iter()
            .any(|h| h["asset"]["folder_id"] == folder_a_id),
        "admin must see Folder A sunset hits"
    );
    assert!(
        admin_hits
            .iter()
            .any(|h| h["asset"]["folder_id"] == folder_b_id),
        "admin must see Folder B sunset hits"
    );

    // Admin queries SecretBob -> finds Bob's Folder B photos
    let (status, _, admin_bob_turn) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{admin_sid}/messages"),
            &[&admin_cookie],
            Some(json!({ "content": "start over with SecretBob" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let bob_hits = admin_bob_turn["hits"].as_array().unwrap();
    assert_eq!(bob_hits.len(), 3);
    assert!(bob_hits
        .iter()
        .all(|h| h["asset"]["folder_id"] == folder_b_id));

    // 2. Viewer session isolation: Viewer CANNOT see, read, message, or delete Admin's session (404)
    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("/api/chat/sessions/{admin_sid}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{admin_sid}/messages"),
            &[&viewer_cookie],
            Some(json!({ "content": "sunset" })),
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::DELETE,
            &format!("/api/chat/sessions/{admin_sid}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 3. Viewer creates own session & lists sessions (only sees own)
    let (status, _, v_sess_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&viewer_cookie],
            Some(json!({})),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let viewer_sid = v_sess_resp["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(v_sess_resp["session"]["title"], "New Chat");

    let (status, _, v_list) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/chat/sessions",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let v_sessions = v_list["items"].as_array().unwrap();
    assert_eq!(v_sessions.len(), 1);
    assert_eq!(v_sessions[0]["id"], viewer_sid);

    // 4. Viewer Turn 1: "sunset" -> ONLY Folder A hits (2 items), zero Folder B leaks
    let (status, _, v_turn1) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{viewer_sid}/messages"),
            &[&viewer_cookie],
            Some(json!({ "content": "sunset" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "viewer turn1: {v_turn1}");
    let v_hits1 = v_turn1["hits"].as_array().unwrap();
    assert_eq!(v_hits1.len(), 2);
    assert!(v_hits1
        .iter()
        .all(|h| h["asset"]["folder_id"] == folder_a_id));

    // 5. Viewer Turn 2: "only videos" -> carries forward semantic_query="sunset" + kind="video"
    let (status, _, v_turn2) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{viewer_sid}/messages"),
            &[&viewer_cookie],
            Some(json!({ "content": "only videos" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "viewer turn2: {v_turn2}");
    assert_eq!(v_turn2["active_filters"]["semantic_query"], "sunset");
    assert_eq!(v_turn2["active_filters"]["kind"], "video");
    let v_hits2 = v_turn2["hits"].as_array().unwrap();
    assert_eq!(v_hits2.len(), 1);
    assert_eq!(v_hits2[0]["asset"]["kind"], "video");
    assert_eq!(v_hits2[0]["asset"]["folder_id"], folder_a_id);
    assert!(v_hits2[0]["timestamp_sec"].as_f64().unwrap() >= 5.0);

    // 6. Viewer Turn 3: asks "start over with SecretBob" -> zero Folder B leaks & zero matches
    let (status, _, v_turn3) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{viewer_sid}/messages"),
            &[&viewer_cookie],
            Some(json!({ "content": "start over with SecretBob" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "viewer turn3: {v_turn3}");
    let v_hits3 = v_turn3["hits"].as_array().unwrap();
    assert!(
        v_hits3
            .iter()
            .all(|h| h["asset"]["folder_id"] == folder_a_id),
        "Folder B must never leak to viewer"
    );
    assert_eq!(
        v_hits3.len(),
        0,
        "Admin-only person SecretBob must yield zero hits for Viewer"
    );

    // 7. Hydrated session detail shows chronological turns and auto-updated title
    let (status, _, v_detail) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("/api/chat/sessions/{viewer_sid}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v_detail["session"]["title"], "sunset");
    let msgs = v_detail["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 6);
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["hits"].as_array().unwrap().len(), 2);

    let (status, _, reply) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{viewer_sid}/messages"),
            &[&viewer_cookie],
            Some(json!({"content":"How many items and favorites are in my library?"})),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["assistant_message"]["content"],
        "Your library has 2 items and 0 favorites."
    );
    assert_eq!(reply["hits"], json!([]));
    assert_eq!(reply["active_filters"], v_turn3["active_filters"]);

    // 8. Delete own session -> 204, subsequent GET -> 404
    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::DELETE,
            &format!("/api/chat/sessions/{viewer_sid}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("/api/chat/sessions/{viewer_sid}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unmatched_person_sentinel_prevents_leaks_even_if_router_emits_admin_person() {
    let pipeline = AiPipeline::deterministic_test()
        .with_chat(Arc::new(SentinelPersonTestRouter(ClassicChatRouter::new())));
    let app = TestHarness::with_pipeline(pipeline);
    let (_admin_id, admin_cookie) = app.initialize_admin().await;

    let folder_a_dir = app._tmp.path().join("sentinel_a");
    let folder_a_id = app
        .create_folder(&admin_cookie, "Sentinel A", &folder_a_dir)
        .await;
    let viewer_cookie = app
        .create_user_and_login(&admin_cookie, "viewer_sent", "viewer", &[&folder_a_id])
        .await;

    write_solid_png(&folder_a_dir.join("sunset_a.png"), 96, 96, [240, 90, 40]);
    app.scan_folder_and_wait(&admin_cookie, &folder_a_id).await;
    app.drain_stage2().await;

    let (status, _, sess) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&viewer_cookie],
            Some(json!({ "title": "Sentinel" })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = sess["session"]["id"].as_str().unwrap();

    let (status, _, msg_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{sid}/messages"),
            &[&viewer_cookie],
            Some(json!({ "content": "force_admin_person" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "sentinel turn: {msg_resp}");
    assert_eq!(msg_resp["hits"], json!([]));
    assert_eq!(msg_resp["total_count"], 0);
}

#[tokio::test]
async fn chat_rejects_a_replayed_question_but_allows_an_intentional_repeat() {
    let app = TestHarness::new_deterministic();
    let (_, cookie) = app.initialize_admin().await;
    let (_, _, created) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&cookie],
            Some(json!({})),
        ))
        .await;
    let id = created["session"]["id"].as_str().unwrap();
    let session = format!("/api/chat/sessions/{id}");
    let path = format!("{session}/messages");
    let ask = |anchor: Option<&str>| {
        let mut payload = json!({"content": "How many items and favourites are in my library?"});
        if let Some(anchor) = anchor {
            payload["after_message_id"] = json!(anchor);
        }
        app.send(TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(payload),
        ))
    };
    let (status, _, first) = ask(Some("")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let last = first["assistant_message"]["id"].as_str().unwrap();
    let (status, _, conflict) = ask(Some("")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["error"]["details"]["refresh_conversation"], true);
    assert_eq!(ask(Some(last)).await.0, StatusCode::OK);
    assert_eq!(ask(Some(last)).await.0, StatusCode::CONFLICT);
    // Existing API clients can still send without a history anchor.
    assert_eq!(ask(None).await.0, StatusCode::OK);
    let (_, _, detail) = app
        .send(TestHarness::req_json(
            Method::GET,
            &session,
            &[&cookie],
            None,
        ))
        .await;
    assert_eq!(detail["messages"].as_array().unwrap().len(), 6, "{detail}");
    assert_eq!(detail["messages"][1]["id"], last);
}

#[tokio::test]
async fn balanced_cold_start_resamples_memory_but_filters_and_pressure_do_not_start_chat() {
    use std::sync::atomic::Ordering;
    use truongphoto_core::ChatTier;

    let app = TestHarness::new_deterministic();
    let (_, cookie) = app.initialize_admin().await;
    app.state.resources.policy.write().gpu_layers = 0;
    app.db
        .write(|db| truongphoto_db::repo::ai::set_chat_tier(db, ChatTier::Tier3, Some(true), 1))
        .await
        .unwrap();
    let (status, _, created) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&cookie],
            Some(json!({})),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["session"]["id"].as_str().unwrap();
    let path = format!("/api/chat/sessions/{id}/messages");
    let ask = |content: &str| {
        app.send(TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(json!({"content":content})),
        ))
    };
    let resources = &app.state.resources;
    // An old reading can be too generous if another app just allocated RAM.
    // No load monitor runs in this harness.
    resources.available.store(u64::MAX, Ordering::Relaxed);
    let (status, _, reply) = ask("Show my newest still photos").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(resources.available.load(Ordering::Relaxed), u64::MAX);
    assert!(!app.state.ai.pipeline().chat.is_loaded());

    let (status, _, totals) = ask("How many items and favourites are in my library?").await;
    assert_eq!(status, StatusCode::OK, "{totals}");
    assert_eq!(
        totals["assistant_message"]["content"],
        "Your library has 0 items and 0 favorites."
    );
    assert_eq!(totals["active_filters"], reply["active_filters"]);
    assert_eq!(resources.available.load(Ordering::Relaxed), u64::MAX);
    assert!(!app.state.ai.pipeline().chat.is_loaded());

    resources.pressure.store(true, Ordering::Relaxed);
    let (status, _, reply) = ask("Find photos of a sunset over a pier").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reranked"], false);
    assert!(!app.state.ai.pipeline().chat.is_loaded());
    assert_eq!(resources.available.load(Ordering::Relaxed), u64::MAX);

    resources.pressure.store(false, Ordering::Relaxed);
    let (status, _, reply) = ask("Find waterfalls in a forest").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // Only check that a new sample was taken. The amount available and
    // whether a large model would fit depend on the machine running this.
    assert_ne!(resources.available.load(Ordering::Relaxed), u64::MAX);
}

#[tokio::test]
async fn chat_tier_hot_swap_rbac_and_tier3_vlm_rerank() {
    let app = TestHarness::new_deterministic();
    // This test exercises tier changes, ordering and reranking with an
    // in-memory fake. A real host's RAM budget must not skip either fake
    // model. Balanced admission and fallback are exercised separately.
    {
        let mut policy = app.state.resources.policy.write();
        policy.mode = truongphoto_server::ai::resources::Mode::Maximum;
        policy.gpu_layers = 0;
    }
    let (_admin_id, admin_cookie) = app.initialize_admin().await;

    let folder_dir = app._tmp.path().join("rerank_folder");
    let folder_id = app
        .create_folder(&admin_cookie, "Rerank Folder", &folder_dir)
        .await;

    let viewer_cookie = app
        .create_user_and_login(&admin_cookie, "viewer_rr", "viewer", &[&folder_id])
        .await;
    let contrib_cookie = app
        .create_user_and_login(&admin_cookie, "contrib_rr", "contributor", &[&folder_id])
        .await;

    write_solid_png(&folder_dir.join("sunset_1.png"), 96, 96, [240, 90, 40]);
    write_solid_png(&folder_dir.join("sunset_2.png"), 96, 96, [238, 88, 38]);
    app.scan_folder_and_wait(&admin_cookie, &folder_id).await;
    app.drain_stage2().await;

    // Locate both asset IDs and set a title override on one so VLM rerank deterministically boosts it
    let (status, _, assets_body) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/assets",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let asset_items = assets_body["items"].as_array().unwrap();
    assert_eq!(asset_items.len(), 2);
    let boosted_id = asset_items[1]["id"].as_str().unwrap().to_string();

    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::PATCH,
            &format!("/api/assets/{boosted_id}/overrides"),
            &[&admin_cookie],
            Some(json!({ "title": "Pier Harbor" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    // Pre-generate 400px thumbnails so Tier 3 reranker reads real WebP bytes from disk
    for item in asset_items {
        let aid = item["id"].as_str().unwrap();
        let (status, headers, _) = app
            .send_raw(TestHarness::req_json(
                Method::GET,
                &format!("/api/media/{aid}/thumb"),
                &[&admin_cookie],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "image/webp");
    }

    // Viewer & Contributor get 403 FORBIDDEN on POST /api/admin/ai/chat-tier
    for cookie in [&viewer_cookie, &contrib_cookie] {
        let (status, _, _) = app
            .send(TestHarness::req_json(
                Method::POST,
                "/api/admin/ai/chat-tier",
                &[cookie],
                Some(json!({ "tier": "tier3", "vlm_rerank_enabled": true })),
            ))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Admin hot-swaps chat tier to tier3 + vlm_rerank_enabled = true
    let mut ws_rx = app.state.ws_tx.subscribe();
    let (status, _, tier_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/admin/ai/chat-tier",
            &[&admin_cookie],
            Some(json!({ "tier": "tier3", "vlm_rerank_enabled": true })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "chat-tier swap: {tier_resp}");
    assert_eq!(tier_resp["active_chat_tier"], "tier3");
    assert_eq!(tier_resp["vlm_rerank_enabled"], true);

    // Zero re-indexing triggered
    let (status, _, dash) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/admin/ai/models",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dash["state"]["active_chat_tier"], "tier3");
    assert_eq!(dash["state"]["vlm_rerank_enabled"], true);
    assert_eq!(dash["queue"]["pending_assets"], 0);
    assert_eq!(dash["queue"]["indexed_assets"], 2);

    let mut saw_ws = false;
    while let Ok(evt) = ws_rx.try_recv() {
        if matches!(evt, WsServerEvent::AiStateChanged { .. }) {
            saw_ws = true;
        }
    }
    assert!(saw_ws, "expected WsServerEvent::AiStateChanged");

    // Next chat turn runs Tier 3 VLM reranking and returns reranked: true
    let (status, _, sess_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&admin_cookie],
            Some(json!({ "title": "Rerank Test" })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = sess_resp["session"]["id"].as_str().unwrap();

    let (status, _, chat_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{sid}/messages"),
            &[&admin_cookie],
            Some(json!({ "content": "sunset pier harbor" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "rerank chat: {chat_resp}");
    assert_eq!(chat_resp["reranked"], true);
    assert_eq!(chat_resp["assistant_message"]["reranked"], true);
    let hits = chat_resp["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["asset"]["id"], boosted_id);
    assert!(hits[0]["match_reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "VLM Reranked"));
    assert!(chat_resp["assistant_message"]["content"]
        .as_str()
        .unwrap()
        .contains("VLM reranked"));

    // Gemma 4 12B (tier2_plus) ships a vision projector, so it can double-check results too
    let (status, _, plus_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/admin/ai/chat-tier",
            &[&admin_cookie],
            Some(json!({ "tier": "tier2_plus", "vlm_rerank_enabled": true })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "tier2_plus swap: {plus_resp}");
    assert_eq!(plus_resp["active_chat_tier"], "tier2_plus");
    assert_eq!(plus_resp["vlm_rerank_enabled"], true);

    let (status, _, plus_chat) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{sid}/messages"),
            &[&admin_cookie],
            Some(json!({ "content": "sunset pier harbor again" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "tier2_plus chat: {plus_chat}");
    assert_eq!(plus_chat["reranked"], true);

    // Hot-swap back to tier0 -> next turn sets reranked: false
    let (status, _, tier0_resp) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/admin/ai/chat-tier",
            &[&admin_cookie],
            Some(json!({ "tier": "tier0", "vlm_rerank_enabled": false })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tier0_resp["active_chat_tier"], "tier0");
    assert_eq!(tier0_resp["vlm_rerank_enabled"], false);

    let (status, _, chat_resp2) = app
        .send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{sid}/messages"),
            &[&admin_cookie],
            Some(json!({ "content": "start over sunset" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chat_resp2["reranked"], false);
}

#[tokio::test]
async fn map_clustering_rbac_config_and_pmtiles_range_security() {
    let app = TestHarness::new_deterministic();
    let (_admin_id, admin_cookie) = app.initialize_admin().await;

    let folder_a_dir = app._tmp.path().join("map_a");
    let folder_b_dir = app._tmp.path().join("map_b");
    let folder_a_id = app
        .create_folder(&admin_cookie, "Map Folder A", &folder_a_dir)
        .await;
    let folder_b_id = app
        .create_folder(&admin_cookie, "Map Folder B", &folder_b_dir)
        .await;

    let viewer_cookie = app
        .create_user_and_login(&admin_cookie, "viewer_map", "viewer", &[&folder_a_id])
        .await;

    write_solid_png(&folder_a_dir.join("tokyo1.png"), 64, 64, [200, 100, 50]);
    write_solid_png(&folder_a_dir.join("tokyo2.png"), 64, 64, [210, 110, 60]);
    write_solid_png(&folder_b_dir.join("paris1.png"), 64, 64, [50, 100, 200]);

    app.scan_folder_and_wait(&admin_cookie, &folder_a_id).await;
    app.scan_folder_and_wait(&admin_cookie, &folder_b_id).await;

    // Assign GPS coordinates via overrides (auto-syncs asset_geo_index)
    let (status, _, all_assets) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/assets",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let items = all_assets["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);

    for item in items {
        let id = item["id"].as_str().unwrap();
        let fid = item["folder_id"].as_str().unwrap();
        let patch = if fid == folder_a_id {
            json!({
                "gps_lat": 35.6762,
                "gps_lon": 139.6503,
                "geo_city": "Tokyo",
                "geo_country": "Japan"
            })
        } else {
            json!({
                "gps_lat": 48.8566,
                "gps_lon": 2.3522,
                "geo_city": "Paris",
                "geo_country": "France"
            })
        };
        let (status, _, _) = app
            .send(TestHarness::req_json(
                Method::PATCH,
                &format!("/api/assets/{id}/overrides"),
                &[&admin_cookie],
                Some(patch),
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    // 1. Clusters & points enforce strict RBAC across Folder A vs Folder B
    let (status, _, admin_clusters) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/clusters?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&zoom=2",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "admin clusters: {admin_clusters}");
    assert_eq!(admin_clusters["total_in_view"], 3);
    assert_eq!(admin_clusters["clusters"].as_array().unwrap().len(), 2);

    let (status, _, viewer_clusters) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/clusters?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&zoom=2",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewer_clusters["total_in_view"], 2);
    let v_clusters = viewer_clusters["clusters"].as_array().unwrap();
    assert_eq!(v_clusters.len(), 1);
    assert_eq!(v_clusters[0]["label"], "Tokyo");
    assert_eq!(v_clusters[0]["count"], 2);

    let (status, _, admin_points) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/points?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&limit=50",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_points["total_count"], 3);
    assert_eq!(admin_points["items"].as_array().unwrap().len(), 3);

    let (status, _, viewer_points) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/points?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&limit=50",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewer_points["total_count"], 2);
    let points_url = "/api/map/points?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&limit=1";
    let (status, _, first) = app
        .send(TestHarness::req_json(
            Method::GET,
            points_url,
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["total_count"], 2);
    assert_eq!(first["items"][0]["id"], viewer_points["items"][0]["id"]);
    let cursor = first["next_cursor"].as_str().expect("map continuation");
    let (status, _, second) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("{points_url}&cursor={cursor}"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["id"], viewer_points["items"][1]["id"]);
    assert_eq!(second["total_count"], 2);
    assert!(second["next_cursor"].is_null());
    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("{points_url}&cursor=bad"),
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let v_pts = viewer_points["items"].as_array().unwrap();
    assert_eq!(v_pts.len(), 2);
    assert!(v_pts.iter().all(|p| p["folder_id"] == folder_a_id));

    // 2. Synthetic PMTiles archive + 206 Partial Content Range + Config
    let synthetic: Vec<u8> = (0..512u32).map(|i| ((i * 31 + 7) % 256) as u8).collect();
    std::fs::create_dir_all(&app.maps_dir).expect("create maps dir");
    std::fs::write(app.maps_dir.join("world.pmtiles"), &synthetic).expect("write world.pmtiles");

    let (status, _, admin_cfg) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/config",
            &[&admin_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "map config: {admin_cfg}");
    assert_eq!(admin_cfg["tile_mode"], "offline_pmtiles");
    assert_eq!(admin_cfg["available_pmtiles"], json!(["world.pmtiles"]));
    assert_eq!(admin_cfg["pmtiles_url"], "/api/map/tiles/world.pmtiles");
    assert_eq!(
        admin_cfg["online_style_url"],
        "https://tiles.openfreemap.org/styles/dark"
    );
    assert_eq!(admin_cfg["total_geotagged"], 3);

    let (status, _, viewer_cfg) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/config",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(viewer_cfg["total_geotagged"], 2);

    // Admin toggles map_tile_mode to online_openfreemap and back
    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::PATCH,
            "/api/admin/settings",
            &[&admin_cookie],
            Some(json!({ "map_tile_mode": "online_openfreemap" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, online_cfg) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/config",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(online_cfg["tile_mode"], "online_openfreemap");

    let (status, _, _) = app
        .send(TestHarness::req_json(
            Method::PATCH,
            "/api/admin/settings",
            &[&admin_cookie],
            Some(json!({ "map_tile_mode": "offline_pmtiles" })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, offline_cfg) = app
        .send(TestHarness::req_json(
            Method::GET,
            "/api/map/config",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offline_cfg["tile_mode"], "offline_pmtiles");

    // 3. PMTiles 206 Partial Content Range streaming & 200 full fetch
    let (status, headers, range_bytes) = app
        .send_raw(TestHarness::req_range(
            "/api/map/tiles/world.pmtiles",
            &[&viewer_cookie],
            Some("bytes=0-127"),
        ))
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers.get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(
        headers.get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-127/512"
    );
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(range_bytes.len(), 128);
    assert_eq!(range_bytes, synthetic[0..128]);

    let (status, headers, full_bytes) = app
        .send_raw(TestHarness::req_range(
            "/api/map/tiles/world.pmtiles",
            &[&viewer_cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(full_bytes, synthetic);

    // 4. Path traversal & invalid extension rejection (400 / 404)
    for bad_path in [
        "/api/map/tiles/..%2F..%2Flibrary.db",
        "/api/map/tiles/bad.txt",
        "/api/map/tiles/..%5C..%5Clibrary.pmtiles",
        "/api/map/tiles/nonexistent.pmtiles",
    ] {
        let (status, _, _) = app
            .send_raw(TestHarness::req_range(bad_path, &[&viewer_cookie], None))
            .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "expected 400 or 404 for {bad_path}, got {status}"
        );
    }

    // 5. Unauthenticated access rejected with 401
    for unauth_uri in [
        "/api/chat/sessions",
        "/api/map/config",
        "/api/map/clusters?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180&zoom=2",
        "/api/map/points?min_lat=-90&max_lat=90&min_lng=-180&max_lng=180",
        "/api/map/tiles/world.pmtiles",
    ] {
        let (status, _, _) = app
            .send(TestHarness::req_json(Method::GET, unauth_uri, &[], None))
            .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "expected 401 for {unauth_uri}"
        );
    }
}

#[tokio::test]
#[ignore = "live real-model AI eval against TP_EVAL_DATA_DIR"]
async fn live_vague_ai_eval() {
    let eval_dir = PathBuf::from(
        std::env::var("TP_EVAL_DATA_DIR")
            .expect("set TP_EVAL_DATA_DIR to a cloned scratch data dir"),
    );
    let mut config = ServerConfig::from_data_dir(eval_dir.clone());
    let bootstrap_secret = "eval-bootstrap-secret-1234567890".to_string();
    config.desktop_bootstrap_token = Some(bootstrap_secret.clone());

    let db = DbHandle::open(&config.db_path).expect("open cloned eval db");
    let gate_key = auth::generate_process_key().expect("gate key");
    let (ws_tx, _) = tokio::sync::broadcast::channel::<WsServerEvent>(64);
    let (_power_tx, power_rx) = watch::channel(PowerState::default());
    let mdns = MdnsHandle::start(config.mdns_hostname.clone(), 38435, false);
    let hardware = truongphoto_ai::hardware::detect_hardware_info();
    let shutdown_token = tokio_util::sync::CancellationToken::new();

    let state = Arc::new(AppState::new(
        db.clone(),
        config,
        gate_key,
        ws_tx,
        power_rx,
        mdns,
        hardware,
        38435,
        shutdown_token,
    ));
    let router = build_router(state.clone());

    let send = |req: Request<Body>| {
        let router = router.clone();
        async move {
            let resp = router.oneshot(req).await.expect("oneshot");
            let status = resp.status();
            let headers = resp.headers().clone();
            let bytes = resp.into_body().collect().await.expect("body").to_bytes();
            let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, headers, json)
        }
    };

    // Authenticate cleanly via official desktop bootstrap on loopback.
    let (status, headers, _) = send(TestHarness::req_json(
        Method::POST,
        "/api/auth/desktop-bootstrap",
        &[],
        Some(json!({ "token": bootstrap_secret })),
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "desktop bootstrap failed");
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| s.split(';').next().filter(|p| p.starts_with("tp_session=")))
        .expect("tp_session cookie")
        .to_string();

    let cases: &[(&str, &str, i64, i64, &[&str])] = &[
        (
            "who are in my pics",
            "answer",
            0,
            0,
            &["sebastian", "aj", "nate", "carson", "colin", "david"],
        ),
        (
            "who is in my photos?",
            "answer",
            0,
            0,
            &["sebastian", "aj", "nate"],
        ),
        (
            "what's in my library?",
            "answer",
            0,
            0,
            &["453", "zoo", "grad", "canon"],
        ),
        (
            "tell me about my photos",
            "answer",
            0,
            0,
            &["453", "canon", "zoo", "grad"],
        ),
        (
            "what trips or folders do I have?",
            "answer",
            0,
            0,
            &["zoo", "grad", "bald", "multnomah", "helens"],
        ),
        ("how many photos do I have?", "answer", 0, 0, &["453"]),
        (
            "what gear do I use?",
            "answer",
            0,
            0,
            &["canon", "r7", "17-40", "100-400"],
        ),
        ("hi", "answer", 0, 0, &[]),
        ("show me cool pics", "search", 10, 500, &[]),
        ("show me my best photos", "search", 10, 500, &[]),
        ("surprise me", "search", 10, 500, &[]),
        ("what did I shoot recently?", "search", 10, 500, &[]),
        ("show me people", "search", 10, 500, &[]),
        ("show me my friends", "search", 10, 500, &[]),
        ("show me nature", "search", 1, 500, &[]),
        ("show me outdoors", "search", 1, 500, &[]),
        ("show me animals", "search", 1, 500, &[]),
        ("show me cool mountain pics", "search", 1, 500, &[]),
        ("show me graduation stuff", "search", 150, 500, &[]),
        ("show me Misty", "search", 5, 30, &[]),
        ("widest angle mountain photos", "search", 1, 500, &[]),
        ("highest ISO zoo photos", "search", 1, 500, &[]),
        ("show me pics at 12mm", "search", 1, 500, &[]),
        ("photos shot with 56mm f/1.4", "search", 1, 500, &[]),
        ("show me summer photos", "search", 1, 500, &[]),
        (
            "photos of Elon Musk",
            "search",
            0,
            0,
            &["elon musk", "known people"],
        ),
        ("photos of a dinosaur", "search", 0, 0, &[]),
    ];

    let mut passed = 0usize;
    let mut total_ms = 0u64;
    let mut warm_ms: Vec<u64> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    for (idx, &(prompt, exp_intent, min_hits, max_hits, mention_any)) in cases.iter().enumerate() {
        let (st_c, _, sess_body) = send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&cookie],
            Some(json!({ "title": "Eval" })),
        ))
        .await;
        assert_eq!(st_c, StatusCode::CREATED);
        let sid = sess_body["session"]["id"].as_str().unwrap();

        let (st_m, _, resp) = send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{sid}/messages"),
            &[&cookie],
            Some(json!({ "content": prompt })),
        ))
        .await;
        assert_eq!(st_m, StatusCode::OK, "chat failed for {prompt}: {resp}");

        let plan = &resp["assistant_message"]["plan"];
        let hits = resp["total_count"].as_i64().unwrap_or(-1);
        let reply = resp["assistant_message"]["content"].as_str().unwrap_or("");
        let intent = plan["intent"].as_str().unwrap_or("search");
        let ms = resp["elapsed_ms"].as_u64().unwrap_or(0);
        total_ms += ms;
        if idx > 0 {
            warm_ms.push(ms);
        }

        let mut errs: Vec<String> = Vec::new();
        if intent != exp_intent {
            errs.push(format!("intent={intent} expected={exp_intent}"));
        }
        if hits < min_hits || hits > max_hits {
            errs.push(format!("hits={hits} expected=[{min_hits}..={max_hits}]"));
        }
        if !mention_any.is_empty() {
            let low = reply.to_ascii_lowercase();
            if !mention_any.iter().any(|m| low.contains(m)) {
                errs.push(format!("reply missing any of {mention_any:?}"));
            }
        }
        if exp_intent == "answer"
            && (!plan["semantic_query"].is_null()
                || !plan["person_names"].as_array().is_none_or(|a| a.is_empty())
                || !plan["location_query"].is_null()
                || !plan["has_people"].is_null()
                || !plan["sort_by"].is_null())
        {
            errs.push(format!("answer turn leaked filters: {plan}"));
        }
        if prompt == "show me summer photos"
            && (!plan["focal_length_min_mm"].is_null() || !plan["focal_length_max_mm"].is_null())
        {
            errs.push(format!(
                "substring 'mm' in summer leaked focal length: {plan}"
            ));
        }

        let tag = if errs.is_empty() {
            passed += 1;
            "PASS"
        } else {
            failures.push(format!("{prompt} => {}", errs.join("; ")));
            "FAIL"
        };
        println!(
            "[{tag}] ({ms}ms) Q={prompt:?} intent={intent} hits={hits} sem={:?} loc={:?} sort={:?} people={:?} has_p={:?}",
            plan["semantic_query"].as_str(),
            plan["location_query"].as_str(),
            plan["sort_by"].as_str(),
            plan["person_names"],
            plan["has_people"],
        );
        println!("       reply: {reply}");
        if !errs.is_empty() {
            println!("       ERRS:  {}", errs.join("; "));
        }
    }

    // Multi-turn stateful refinement & filter removal test in a single session.
    let (st_c, _, sess_body) = send(TestHarness::req_json(
        Method::POST,
        "/api/chat/sessions",
        &[&cookie],
        Some(json!({ "title": "Multi-Turn Eval" })),
    ))
    .await;
    assert_eq!(st_c, StatusCode::CREATED);
    let mt_sid = sess_body["session"]["id"].as_str().unwrap().to_string();

    let mt_steps: &[(&str, &str, i64)] = &[
        ("who are in my pics", "answer", 0),
        ("show me photos of Sebastian", "search", 50),
        ("only at Multnomah Falls", "search", 0),
        ("remove the location filter", "search", 50),
    ];
    let mut mt_passed = 0usize;
    for &(q, exp_intent, min_hits) in mt_steps {
        let (st_m, _, resp) = send(TestHarness::req_json(
            Method::POST,
            &format!("/api/chat/sessions/{mt_sid}/messages"),
            &[&cookie],
            Some(json!({ "content": q })),
        ))
        .await;
        assert_eq!(st_m, StatusCode::OK);
        let plan = &resp["assistant_message"]["plan"];
        let hits = resp["total_count"].as_i64().unwrap_or(-1);
        let intent = plan["intent"].as_str().unwrap_or("search");
        let ms = resp["elapsed_ms"].as_u64().unwrap_or(0);
        warm_ms.push(ms);
        let ok = intent == exp_intent && hits >= min_hits;
        if ok {
            mt_passed += 1;
        } else {
            failures.push(format!(
                "MULTI-TURN {q:?} => intent={intent} (exp {exp_intent}), hits={hits} (min {min_hits}), plan={plan}"
            ));
        }
        println!(
            "[MT {}] ({ms}ms) Q={q:?} intent={intent} hits={hits} loc={:?} people={:?}",
            if ok { "PASS" } else { "FAIL" },
            plan["location_query"].as_str(),
            plan["person_names"],
        );
    }

    let avg_warm = if warm_ms.is_empty() {
        0
    } else {
        warm_ms.iter().sum::<u64>() / warm_ms.len() as u64
    };
    println!(
        "\nLIVE EVAL SUMMARY: {passed}/{} single-turn + {mt_passed}/{} multi-turn passed | avg warm latency: {avg_warm}ms (total {total_ms}ms)",
        cases.len(),
        mt_steps.len()
    );
    assert!(
        failures.is_empty(),
        "Live vague AI eval failures:\n{}",
        failures.join("\n")
    );
}

/// Opt-in local test. Only paths to installed model files are shared.
/// The database, settings, working files and images all live in a temporary directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TP_TEST_MODELS and installed Tier 3, OCR, face and image models"]
async fn local_installed_models_release() {
    use truongphoto_core::AiTier;
    let models = PathBuf::from(std::env::var_os("TP_TEST_MODELS").expect("TP_TEST_MODELS"));
    let scratch = TempDir::new().unwrap();
    let app = TestHarness::with_pipeline(AiPipeline::production(&models, scratch.path()));
    let (_, cookie) = app.initialize_admin().await;
    let request = |method, path: &str, body| TestHarness::req_json(method, path, &[&cookie], body);
    let check = || app.send(request(Method::GET, "/api/chat/runtime", None));
    let (status, _, initial) = check().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["chat_bytes"], 0);
    assert_eq!(initial["analysis_sessions"], 0);
    app.db
        .write(|c| truongphoto_db::repo::ai::set_chat_tier(c, ChatTier::Tier3, Some(true), 10))
        .await
        .unwrap();
    let set = |patch| {
        app.send(request(
            Method::POST,
            "/api/admin/ai/resources",
            Some(patch),
        ))
    };
    assert_eq!(
        set(json!({"context":4096,"gpu_layers":16,"cpu_threads":4}))
            .await
            .0,
        StatusCode::OK
    );
    let (_, _, sess) = app
        .send(request(Method::POST, "/api/chat/sessions", Some(json!({}))))
        .await;
    let sid = sess["session"]["id"].as_str().unwrap();
    let path = format!("/api/chat/sessions/{sid}/messages");
    let ask = || {
        app.send(request(
            Method::POST,
            &path,
            Some(json!({"content":"Show my favorites from 2023"})),
        ))
    };
    // Balanced handles simple date and favorite filters without inference.
    // Request Maximum explicitly for the warm, unload and cancel checks.
    let (code, _, direct) = ask().await;
    assert_eq!(code, StatusCode::OK, "{direct}");
    assert_eq!(direct["active_filters"]["favorite"], true);
    assert_eq!(check().await.2["chat_bytes"], 0);
    assert_eq!(set(json!({"mode":"maximum"})).await.0, StatusCode::OK);
    let started = std::time::Instant::now();
    let (code, _, json) = ask().await;
    assert_eq!(code, StatusCode::OK, "{json}");
    let (_, _, ready) = check().await;
    println!("Text turn in {:?}. Initial RAM {}, chat RAM {}, context {}, phase {}, CPU only {}, visual {}",
        started.elapsed(),initial["ram_bytes"],ready["chat_bytes"],ready["context"],ready["phase"],ready["cpu_only"],ready["visual"]);
    assert_eq!(ready["phase"], "ready", "{ready}");
    println!("Direct load requested by sidecar {}", ready["direct_load"]);
    assert_eq!(ready["visual"], false);
    assert_eq!(ready["context"], 4096);
    assert!(ready["chat_bytes"].as_u64().unwrap() > 0);
    let warm = std::time::Instant::now();
    assert_eq!(ask().await.0, StatusCode::OK);
    println!("Repeat turn in {:?}", warm.elapsed());
    assert_eq!(check().await.2["phase"], "ready");
    let before = std::time::Instant::now();
    assert_eq!(
        app.send(request(Method::POST, "/api/admin/ai/unload", None))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, _, unloaded) = check().await;
    println!(
        "Unload in {:?}, chat RAM {}",
        before.elapsed(),
        unloaded["chat_bytes"]
    );
    assert_eq!(unloaded["chat_bytes"], 0);
    let mut second = request(
        Method::POST,
        &path,
        Some(json!({"content":"Find blue skies in 2024"})),
    );
    second
        .headers_mut()
        .insert("x-chat-request", "cancel-starting".parse().unwrap());
    let cancel = async {
        for _ in 0..400 {
            if app.state.ai.pipeline().chat.runtime_info().loading {
                let at = std::time::Instant::now();
                assert_eq!(
                    app.send(request(
                        Method::POST,
                        "/api/chat/stop/cancel-starting",
                        None
                    ))
                    .await
                    .0,
                    StatusCode::NO_CONTENT
                );
                return at;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("The test sidecar never entered the loading phase");
    };
    let ((code, _, response), at) = tokio::join!(app.send(second), cancel);
    println!(
        "Stopped a cold launch in {:?}. Status {code}.",
        at.elapsed()
    );
    assert_eq!(code, StatusCode::CONFLICT, "{response}");
    let (_, _, after_stop) = check().await;
    assert_eq!(after_stop["chat_bytes"], 0);
    assert_eq!(after_stop["busy"], false);
    assert_eq!(after_stop["analysis_sessions"], 0);
    if std::env::var_os("TP_TEST_VISUAL").is_some() {
        use truongphoto_ai::{chat::ChatOptions, RerankCandidate};
        let pipe = app.state.ai.pipeline().clone();
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || {
            pipe.chat.prepare(ChatOptions {
                context: 4096,
                cpu_threads: 4,
                gpu_layers: 16,
                visual: false,
                ..Default::default()
            });
            let mut candidates = vec![
                RerankCandidate {
                    asset_id: "a".into(),
                    score: 0.8,
                    thumb_bytes: vec![],
                    caption_hint: None,
                },
                RerankCandidate {
                    asset_id: "b".into(),
                    score: 0.7,
                    thumb_bytes: vec![],
                    caption_hint: None,
                },
            ];
            assert!(pipe
                .chat
                .rerank_thumbnails(ChatTier::Tier3, "blue", &candidates)
                .unwrap()
                .is_none());
            assert!(!pipe.chat.is_loaded());
            for (candidate, color) in candidates.iter_mut().zip([[10u8, 20, 230], [240, 20, 10]]) {
                let img = image::RgbImage::from_pixel(256, 256, image::Rgb(color));
                image::codecs::jpeg::JpegEncoder::new(&mut candidate.thumb_bytes)
                    .encode_image(&img)
                    .unwrap();
            }
            let output = pipe
                .chat
                .rerank_thumbnails(ChatTier::Tier3, "an image that is mostly blue", &candidates)
                .unwrap()
                .expect("visual response");
            println!(
                "Synthetic visual reranking returned {} results",
                output.ordered_asset_ids.len()
            );
            assert!(!output.ordered_asset_ids.is_empty());
        })
        .await
        .unwrap();
        let (_, _, visual) = check().await;
        println!(
            "Visual pass in {:?}, RAM {}, context {}",
            started.elapsed(),
            visual["chat_bytes"],
            visual["context"]
        );
        assert_eq!(visual["visual"], true);
        assert_eq!(visual["context"], 16384);
        let owner = app.state.clone();
        tokio::task::spawn_blocking(move || {
            owner.resources.policy.write().chat_idle_secs = 0;
            owner.resources.idle_evict(owner.ai.pipeline(), false);
        })
        .await
        .unwrap();
        assert_eq!(check().await.2["chat_bytes"], 0);
    }
    let pipe = app.state.ai.pipeline().clone();
    tokio::task::spawn_blocking(move || {
        let img = image::RgbImage::from_pixel(640, 480, image::Rgb([76, 90, 130]));
        assert!(pipe.faces.detect_and_embed(&img).unwrap().is_empty());
        let _ = pipe.ocr.recognize(&img).unwrap();
        let v = pipe.vision.embed_text(AiTier::Tier3, "a blue sky").unwrap();
        assert_eq!(v.len(), AiTier::Tier3.dim());
        assert!(v.iter().all(|x| x.is_finite()));
        println!(
            "Execution provider {}, cached sessions {}",
            pipe.ort.ep_name(),
            pipe.ort.cached_session_count()
        );
    })
    .await
    .unwrap();
    assert!(app.state.ai.pipeline().ort.cached_session_count() >= 3);
    assert_eq!(set(json!({"mode":"gaming"})).await.0, StatusCode::OK);
    assert_eq!(ask().await.0, StatusCode::OK);
    let (_, _, end) = check().await;
    println!(
        "Gaming after Basic prompt. Chat RAM {}, analysis sessions {}",
        end["chat_bytes"], end["analysis_sessions"]
    );
    assert_eq!(end["phase"], "basic");
    assert_eq!(end["chat_bytes"], 0);
    assert_eq!(end["analysis_sessions"], 0);
    app.state.ai.shutdown();
}

#[tokio::test]
async fn opening_chat_skips_host_diagnostics_and_model_inventory() {
    let app = TestHarness::new_deterministic();
    let (_, cookie) = app.initialize_admin().await;
    let query = |url: &str| app.send(TestHarness::req_json(Method::GET, url, &[&cookie], None));
    let (code, _, status) = query("/api/chat/runtime?compact=true").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(status["chat_bytes"], 0);
    assert!(status["policy"].is_object());
    assert!(status.get("analysis_available").is_none());
    assert!(status.get("system_cpu_percent").is_none());
    assert!(app.state.resources.usage.lock().is_none());
    assert!(!app.state.ai.pipeline().chat.is_loaded());

    let (_, _, full) = query("/api/chat/runtime").await;
    assert_eq!(full["phase"], status["phase"]);
    assert!(full["analysis_available"].is_boolean());
    assert!(full["system_cpu_percent"].is_number());
}

#[tokio::test]
async fn chat_reply_preview_keeps_navigation_and_full_results_on_demand() {
    let app = TestHarness::new_deterministic();
    let (_, cookie) = app.initialize_admin().await;
    let root = app._tmp.path().join("preview");
    let folder = app.create_folder(&cookie, "Preview", &root).await;
    for i in 0..12u8 {
        write_solid_png(
            &root.join(format!("frame-{i}.png")),
            96,
            96,
            [i * 17, 100, 44],
        );
    }
    app.scan_folder_and_wait(&cookie, &folder).await;
    let (_, _, create) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&cookie],
            Some(json!({"title":"Preview"})),
        ))
        .await;
    let sid = create["session"]["id"].as_str().unwrap();
    let path = format!("/api/chat/sessions/{sid}/messages");
    let post = || {
        TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(json!({"content":"Show my newest photos"})),
        )
    };
    let mut req = post();
    req.headers_mut()
        .insert("x-chat-preview", "1".parse().unwrap());
    let (status, _, preview) = app.send(req).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["total_count"], 12);
    assert_eq!(preview["hits"], json!([]));
    let reply = &preview["assistant_message"];
    let first = reply["hits"].as_array().unwrap();
    let rest = reply["remaining_hit_ids"].as_array().unwrap();
    assert_eq!((first.len(), rest.len()), (8, 4));
    let id = reply["id"].as_str().unwrap();
    let (status, _, expanded) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("{path}/{id}/hits"),
            &[&cookie],
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let all = expanded.as_array().unwrap();
    assert_eq!(all.len(), 12);
    let ids = |hits: &[Value]| {
        hits.iter()
            .map(|hit| hit["asset"]["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(first), ids(&all[..8]));
    assert_eq!(rest, &ids(&all[8..]));
    let (status, _, original) = app.send(post()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(original["hits"].as_array().unwrap().len(), 12);
    assert_eq!(original["assistant_message"]["hits"], original["hits"]);
    assert!(original["assistant_message"]
        .get("remaining_hit_ids")
        .is_none());
    assert!(
        serde_json::to_vec(&preview).unwrap().len() < serde_json::to_vec(&original).unwrap().len()
    );
}

#[tokio::test]
async fn chat_disambiguates_same_names_and_reuses_the_choice_in_search() {
    let app = TestHarness::new_deterministic();
    let (_, cookie) = app.initialize_admin().await;
    let root = app._tmp.path().join("names");
    let folder = app.create_folder(&cookie, "Names", &root).await;
    write_solid_png(&root.join("a.png"), 96, 96, [230, 80, 40]);
    write_solid_png(&root.join("b.png"), 96, 96, [31, 80, 230]);
    app.scan_folder_and_wait(&cookie, &folder).await;
    app.drain_stage2().await;
    app.db
        .write(|db| {
            db.execute_batch(
                "INSERT INTO people(id,name,created_at_ms,updated_at_ms)
            VALUES ('a','Alex',1,1),('b','Alex',1,1),('z','Alex',1,1);
            UPDATE faces SET person_id='a', assigned_by='manual';
            UPDATE faces SET person_id='b' WHERE id=(SELECT id FROM faces ORDER BY id LIMIT 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, _, create) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/sessions",
            &[&cookie],
            Some(json!({"title":"Names"})),
        ))
        .await;
    let sid = create["session"]["id"].as_str().unwrap();
    let path = format!("/api/chat/sessions/{sid}/messages");
    let ask = |choices: Value| {
        TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(json!({"content":"Show me photos of Alex","person_choices":choices})),
        )
    };
    for choices in [json!({}), json!({"alex":"z"})] {
        let (code, _, reply) = app.send(ask(choices)).await;
        assert!(code.is_client_error(), "{reply}");
        let detail = &reply["error"]["details"];
        assert_eq!(detail["choose_person"], "alex", "{reply}");
        assert_eq!(detail["people"].as_array().unwrap().len(), 2);
    }
    let (status, _, reply) = app.send(ask(json!({"alex":"b"}))).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["total_count"], 1, "{reply}");
    let plan = &reply["active_filters"];
    assert_eq!(plan["person_choices"]["alex"], "b");
    let (status, _, open) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/resolve",
            &[&cookie],
            Some(plan.clone()),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{open}");
    assert_eq!(open["person_ids"], json!(["b"]));
    let (_, _, exclude) = app
        .send(TestHarness::req_json(
            Method::POST,
            "/api/chat/resolve",
            &[&cookie],
            Some(json!({"exclude_person_names":["Alex"],"person_choices":{"alex":"a"}})),
        ))
        .await;
    assert_eq!(exclude["exclude_person_ids"], json!(["a"]));

    for text in [
        "Only show favorites",
        "Remove the Favorites filter",
        "Clear filters",
    ] {
        let (code, _, response) = app
            .send(TestHarness::req_json(
                Method::POST,
                &path,
                &[&cookie],
                Some(json!({"content":text})),
            ))
            .await;
        assert_eq!(code, StatusCode::OK, "{text}: {response}");
        let filters = &response["active_filters"];
        if text == "Clear filters" {
            assert!(filters["person_choices"]["alex"].is_null());
            assert_eq!(filters["person_names"], json!([]));
        } else {
            assert_eq!(filters["person_choices"]["alex"], "b", "{text}: {response}");
            if text == "Remove the Favorites filter" {
                assert!(filters["favorite"].is_null());
                assert_eq!(response["total_count"], 1);
            } else {
                assert_eq!(filters["favorite"], true);
            }
        }
    }

    // Same first name, different full names. A negative filter must
    // offer the picker too, then apply exactly the chosen exclusion.
    app.db
        .write(|db| {
            db.execute_batch(
                "UPDATE people SET name='Alex Lin' WHERE id='a';
                          UPDATE people SET name='Alex Robertson' WHERE id='b';",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let search = |content: &str| {
        TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(json!({"content": content})),
        )
    };
    for (content, expected) in [
        ("Show photos of Alex Lin or Alex Robertson", 2),
        ("Remove the Or person: Alex Robertson filter", 1),
        ("Show photos of Alex Lin and Alex Robertson", 0),
    ] {
        let (status, _, result) = app.send(search(content)).await;
        assert_eq!(status, StatusCode::OK, "{content}: {result}");
        assert_eq!(result["total_count"], expected, "{content}: {result}");
        assert_eq!(
            result["active_filters"]["match_any_person"]
                .as_bool()
                .unwrap_or(false),
            expected == 2
        );
    }
    let (status, _, _) = app.send(search("Clear filters")).await;
    assert_eq!(status, StatusCode::OK);
    let without = |choices: Value| {
        TestHarness::req_json(
            Method::POST,
            &path,
            &[&cookie],
            Some(json!({"content":"Show photos without Alex","person_choices":choices})),
        )
    };
    let (status, _, picker) = app.send(without(json!({}))).await;
    assert!(status.is_client_error(), "{picker}");
    let options = &picker["error"]["details"];
    assert_eq!(options["choose_person"], "alex");
    assert_eq!(options["people"].as_array().unwrap().len(), 2);
    let (status, _, filtered) = app.send(without(json!({"alex":"b"}))).await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(
        filtered["active_filters"]["exclude_person_names"],
        json!(["Alex"])
    );
    assert_eq!(filtered["active_filters"]["person_names"], json!([]));
    assert_eq!(filtered["active_filters"]["person_choices"]["alex"], "b");
    assert_eq!(filtered["total_count"], 1, "{filtered}");
    assert_ne!(
        filtered["hits"][0]["asset"]["id"],
        reply["hits"][0]["asset"]["id"]
    );
}

#[tokio::test]
async fn stop_during_routing_releases_slot_and_never_saves_a_partial_turn() {
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct SlowRouter {
        started: AtomicBool,
        stopped: AtomicBool,
    }
    impl ChatRouterBackend for SlowRouter {
        fn route_turn(
            &self,
            _: ChatTier,
            _: &ChatTurnInput,
        ) -> Result<RouterPlan, truongphoto_ai::AiError> {
            self.started.store(true, Ordering::Release);
            for _ in 0..1000 {
                if self.stopped.load(Ordering::Acquire) {
                    return Err(truongphoto_ai::AiError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            panic!("Stop did not reach the active router")
        }
        fn rerank_thumbnails(
            &self,
            _: ChatTier,
            _: &str,
            _: &[RerankCandidate],
        ) -> Result<Option<RerankResult>, truongphoto_ai::AiError> {
            Ok(None)
        }
        fn evict_idle(&self, _: Duration) -> usize {
            0
        }
        fn is_loaded(&self) -> bool {
            false
        }
        fn interrupt(&self) {
            self.stopped.store(true, Ordering::Release);
        }
    }
    let router = Arc::new(SlowRouter::default());
    let app =
        TestHarness::with_pipeline(AiPipeline::deterministic_test().with_chat(router.clone()));
    let (_, cookie) = app.initialize_admin().await;
    let post = |path: &str, body| TestHarness::req_json(Method::POST, path, &[&cookie], body);
    let (_, _, s) = app.send(post("/api/chat/sessions", Some(json!({})))).await;
    let sid = s["session"]["id"].as_str().unwrap();
    let mut question = post(
        &format!("/api/chat/sessions/{sid}/messages"),
        Some(json!({"content":"some photo"})),
    );
    question
        .headers_mut()
        .insert("x-chat-request", "active-turn".parse().unwrap());
    let stop = async {
        while !router.started.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(
            app.send(post(
                "/api/admin/ai/resources",
                Some(json!({"context": 4096}))
            ))
            .await
            .0,
            StatusCode::CONFLICT
        );
        assert!(!router.stopped.load(Ordering::Acquire));
        assert_eq!(
            app.send(post("/api/chat/stop/older-turn", None)).await.0,
            StatusCode::NO_CONTENT
        );
        assert!(!router.stopped.load(Ordering::Acquire));
        assert_eq!(
            app.send(post("/api/chat/stop/active-turn", None)).await.0,
            StatusCode::NO_CONTENT
        );
    };
    let ((status, _, error), _) = tokio::time::timeout(Duration::from_secs(6), async {
        tokio::join!(app.send(question), stop)
    })
    .await
    .unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert!(!app.state.resources.busy());
    let (_, _, history) = app
        .send(TestHarness::req_json(
            Method::GET,
            &format!("/api/chat/sessions/{sid}"),
            &[&cookie],
            None,
        ))
        .await;
    assert_eq!(history["messages"], json!([]));
}
