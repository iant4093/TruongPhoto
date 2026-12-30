use crate::extractors::AuthSession;
use crate::state::AppState;
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use truongphoto_core::{Role, WsClientMessage, WsServerEvent, APP_VERSION};
use truongphoto_db::repo;

fn parse_host_port(authority: &str, default_port: Option<u16>) -> Option<(String, Option<u16>)> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    let uri: axum::http::Uri = format!("http://{trimmed}").parse().ok()?;
    let host = uri.host()?.trim_matches(['[', ']']).to_ascii_lowercase();
    let port = uri.port_u16().or(default_port);
    Some((host, port))
}

pub(crate) fn is_same_origin_request(
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
) -> bool {
    let is_loopback_peer = peer_ip.is_none_or(|ip| ip.is_loopback());

    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        // No Origin header: honor Sec-Fetch-Site when present (e.g. non-CORS browser navigations).
        if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if sfs.eq_ignore_ascii_case("cross-site") {
                return false;
            }
        }
        return true;
    };

    let origin_trimmed = origin.trim();
    if origin_trimmed.is_empty() || origin_trimmed.eq_ignore_ascii_case("null") {
        return false;
    }

    let Ok(origin_uri) = origin_trimmed.parse::<axum::http::Uri>() else {
        return false;
    };
    let Some(scheme) = origin_uri.scheme_str() else {
        return false;
    };
    let Some(origin_host_raw) = origin_uri.host() else {
        return false;
    };
    let origin_host = origin_host_raw
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let origin_default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        "tauri" => None,
        _ => return false,
    };
    let origin_port = origin_uri.port_u16().or(origin_default_port);

    // Evaluate loopback-restricted Tauri desktop WebView origins BEFORE `Sec-Fetch-Site: cross-site`,
    // because Windows WebView2 sends `Origin: http://tauri.localhost` + `Sec-Fetch-Site: cross-site`
    // when talking to the embedded `http://127.0.0.1:<port>` server.
    let desktop_origin = (scheme.eq_ignore_ascii_case("tauri") && origin_host == "localhost")
        || ((scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && origin_host == "tauri.localhost");
    if is_loopback_peer && desktop_origin {
        return true;
    }
    #[cfg(debug_assertions)]
    if is_loopback_peer
        && scheme.eq_ignore_ascii_case("http")
        && (origin_host == "localhost" || origin_host == "127.0.0.1")
        && origin_port == Some(1420)
    {
        return true;
    }

    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if sfs.eq_ignore_ascii_case("cross-site") {
            return false;
        }
    }

    // Honor `X-Forwarded-Host` / `X-Forwarded-Proto` from trusted loopback reverse proxies (e.g. Tailscale Serve).
    let target_default_port = if is_loopback_peer
        && headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
    {
        Some(443)
    } else {
        origin_default_port
    };

    let target_authority = if is_loopback_peer {
        headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
    } else {
        headers.get(header::HOST).and_then(|v| v.to_str().ok())
    };

    let Some(req_host) = target_authority else {
        return false;
    };
    let Some((req_host_norm, req_port)) = parse_host_port(req_host, target_default_port) else {
        return false;
    };

    origin_host == req_host_norm && origin_port == req_port
}

/// Authenticated WebSocket upgrade endpoint (`GET /api/ws`).
pub async fn ws_handler(
    auth: AuthSession,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if !is_same_origin_request(&headers, Some(auth.peer.peer_ip)) {
        return (StatusCode::FORBIDDEN, "Cross-origin WebSocket rejected.").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state, auth))
}

async fn event_for_recipient(
    state: &AppState,
    user_id: &str,
    role: Role,
    event: WsServerEvent,
) -> truongphoto_db::DbResult<Option<WsServerEvent>> {
    // Never send the original batch. One selection can cross multiple folders,
    // and access or a star may have changed while the socket was catching up.
    if let WsServerEvent::FavoritesChanged {
        asset_ids,
        is_favorite,
    } = event
    {
        let uid = user_id.to_owned();
        let visible = state
            .db
            .read(move |conn| {
                repo::assets::visible_favorite_changes(conn, &uid, &asset_ids, is_favorite)
            })
            .await?;
        return Ok(
            (!visible.is_empty()).then_some(WsServerEvent::FavoritesChanged {
                asset_ids: visible,
                is_favorite,
            }),
        );
    }
    if role == Role::Admin {
        return Ok(Some(event));
    }
    let allowed = match &event {
        WsServerEvent::SettingsChanged { .. }
        | WsServerEvent::TailscaleStatusChanged { .. }
        | WsServerEvent::AiStateChanged { .. }
        | WsServerEvent::JobProgress { .. }
        | WsServerEvent::PowerStateChanged { .. }
        | WsServerEvent::ThrottleStateChanged { .. } => false,
        // Library-wide changes (Trash, stacks) carry no photo data: everyone reloads.
        WsServerEvent::FolderChanged { folder_id, .. } if folder_id == "all" => true,
        WsServerEvent::FolderChanged { folder_id, .. } => {
            let uid = user_id.to_string();
            let fid = folder_id.clone();
            state
                .db
                .read(move |conn| {
                    let allowed = repo::users::get_allowed_folder_ids(conn, &uid)?;
                    Ok(allowed.iter().any(|id| id == &fid))
                })
                .await?
        }
        _ => true,
    };
    Ok(allowed.then(|| sanitize_ws_event_for_role(role, event)))
}

fn sanitize_ws_event_for_role(role: Role, event: WsServerEvent) -> WsServerEvent {
    if role == Role::Admin {
        return event;
    }
    match event {
        WsServerEvent::Heartbeat { uptime_secs, .. } => WsServerEvent::Heartbeat {
            uptime_secs,
            process_ram_bytes: 0,
            process_cpu_percent: 0.0,
            system_cpu_percent: 0.0,
            db_size_bytes: 0,
            active_jobs: 0,
        },
        other => other,
    }
}

// App-specific codes shared with WsClient. A transport interruption must
// remain retryable without clearing an otherwise valid library.
fn access_close(revoked: bool) -> Message {
    let (code, reason) = if revoked {
        (4001, "Session ended")
    } else {
        (4003, "Access changed")
    };
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn verify_ws_session_role(
    state: &AppState,
    token_hash: &str,
) -> truongphoto_db::DbResult<Option<Role>> {
    let hash = token_hash.to_string();
    let now_ms = chrono::Utc::now().timestamp_millis();
    state
        .db
        .read(move |conn| {
            let Some(session) =
                repo::sessions::find_active_session_by_token_hash(conn, &hash, now_ms)?
            else {
                return Ok(None);
            };
            let Some(user) = repo::users::get_user_by_id(conn, &session.user_id)? else {
                return Ok(None);
            };
            if user.disabled_at_ms.is_some() {
                return Ok(None);
            }
            Ok(Some(user.role))
        })
        .await
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, auth: AuthSession) {
    let (mut sender, mut receiver) = socket.split();
    let current_role = auth.user.role;
    let user_id = auth.user.id.clone();
    let token_hash = auth.session.token_hash.clone();

    // Start receiving changes before telling the page that it is live.
    let mut rx = state.ws_tx.subscribe();
    let connected = WsServerEvent::Connected {
        server_version: APP_VERSION.to_string(),
        user_id: user_id.clone(),
        role: current_role,
    };
    if let Ok(json) = serde_json::to_string(&connected) {
        if sender.send(Message::text(json)).await.is_err() {
            return;
        }
    }

    if current_role == Role::Admin {
        // Folder exports are not scanner jobs. Replay them for admins in
        // case a completion arrived during a brief disconnect.
        let mut updates = state.exports.lock().snapshot();
        // A remote link may have been detected between the initial library
        // summary and this subscription. A pending check will send its own event.
        if let Some(status) =
            state
                .tailscale
                .compact_status(state.bound_port, &state.ws_tx, &state.shutdown_token)
        {
            updates.push(WsServerEvent::TailscaleStatusChanged { status });
        }
        for event in updates {
            if let Ok(json) = serde_json::to_string(&event) {
                if sender.send(Message::text(json)).await.is_err() {
                    return;
                }
            }
        }
    }

    let shutdown = state.shutdown_token.clone();
    let mut auth_recheck = tokio::time::interval(Duration::from_secs(15));
    auth_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    auth_recheck.tick().await;

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                let _ = sender.send(Message::Close(None)).await;
                break;
            }
            _ = auth_recheck.tick() => {
                match verify_ws_session_role(&state, &token_hash).await {
                    Ok(Some(role)) if role == current_role => {}
                    Ok(role) => {
                        let _ = sender.send(access_close(role.is_none())).await;
                        break;
                    }
                    Err(_) => {
                        let _ = sender.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            inbound = receiver.next() => {
                match inbound {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(WsClientMessage::Ping) = serde_json::from_str::<WsClientMessage>(text.as_str()) {
                            if let Ok(pong) = serde_json::to_string(&WsServerEvent::Pong) {
                                if sender.send(Message::text(pong)).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            evt = rx.recv() => {
                match evt {
                    Ok(WsServerEvent::AccessChanged { user_id: changed, revoked }) => {
                        if changed == user_id {
                            let _ = sender.send(access_close(revoked)).await;
                            break;
                        }
                    }
                    Ok(event) => {
                        let outbound = match event_for_recipient(&state, &user_id, current_role, event).await {
                            Ok(Some(outbound)) => outbound,
                            Ok(None) => continue,
                            // Reconnect for a fresh snapshot if visibility could not be checked.
                            Err(_) => break,
                        };
                        if let Ok(json) = serde_json::to_string(&outbound) {
                            if sender.send(Message::text(json)).await.is_err() {
                                break;
                            }
                        }
                    }
                    // This client fell behind (slow phone link) and missed events: close the
                    // socket so it reconnects and reloads, rather than silently showing stale
                    // photos and folders.
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Spawns the 5-second `WsServerEvent::Heartbeat` task and `power_rx` watcher task.
pub fn spawn_background_broadcasters(state: Arc<AppState>) -> Vec<tokio::task::JoinHandle<()>> {
    let heartbeat_state = state.clone();
    let heartbeat_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate t=0 tick so first heartbeat fires after 5s.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = heartbeat_state.shutdown_token.cancelled() => break,
                _ = interval.tick() => {
                    if heartbeat_state.ws_tx.receiver_count() == 0 {
                        continue;
                    }
                    let active_jobs = heartbeat_state
                        .db
                        .read(repo::jobs::count_active_jobs)
                        .await
                        .unwrap_or(0);
                    let host = heartbeat_state.clone();
                    let (usage, db_size_bytes) = tokio::join!(
                        tokio::task::spawn_blocking(move || host.process_usage()),
                        heartbeat_state.database_bytes(true),
                    );
                    let Ok(usage) = usage else { continue };
                    let evt = WsServerEvent::Heartbeat {
                        uptime_secs: heartbeat_state.started_at.elapsed().as_secs(),
                        process_ram_bytes: usage.ram_bytes,
                        process_cpu_percent: usage.cpu_percent,
                        system_cpu_percent: usage.system_cpu_percent,
                        db_size_bytes,
                        active_jobs,
                    };
                    let _ = heartbeat_state.ws_tx.send(evt);
                }
            }
        }
    });

    let power_state = state.clone();
    let mut power_rx = state.power_rx.clone();
    let power_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = power_state.shutdown_token.cancelled() => break,
                changed = power_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let power = *power_rx.borrow_and_update();
                    let _ = power_state.ws_tx.send(WsServerEvent::PowerStateChanged { power });
                }
            }
        }
    });

    vec![heartbeat_task, power_task]
}
