use crate::backup_scheduler::list_backup_snapshots;
use crate::error::AppError;
use crate::extractors::RbacContext;
use crate::state::AppState;
use axum::{extract::State, Json};
use serde::Serialize;
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use sysinfo::System;
use truongphoto_core::{
    BackupSnapshotView, HardwareInfo, LibraryStats, PowerState, Role, ThrottleStatus, APP_VERSION,
};
use truongphoto_db::repo;

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub uptime_secs: u64,
    pub initialized: bool,
}

#[derive(Debug, Serialize)]
pub struct SystemInfoResponse {
    pub version: &'static str,
    pub platform: &'static str,
    pub arch: &'static str,
    pub hostname: String,
    pub port: u16,
    pub lan_urls: Vec<String>,
    pub mdns_enabled: bool,
    pub mdns_active: bool,
    pub mdns_url: Option<String>,
    pub desktop_pin_lock: bool,
    pub hardware: HardwareInfo,
    pub stats: LibraryStats,
    pub power: PowerState,
    pub last_backup: Option<BackupSnapshotView>,
    /// Why the last scheduled backup failed, if it did (administrators only).
    pub backup_error: Option<String>,
    pub throttle: ThrottleStatus,
    pub tailscale_url: Option<String>,
}

/// `GET /api/health` (Public).
pub async fn health(State(state): State<Arc<AppState>>) -> Result<Json<HealthResponse>, AppError> {
    let initialized = state.db.read(repo::settings::is_setup_completed).await?;
    Ok(Json(HealthResponse {
        status: "ok",
        version: APP_VERSION,
        uptime_secs: state.started_at.elapsed().as_secs(),
        initialized,
    }))
}

#[derive(serde::Deserialize)]
pub struct SystemInfoQuery {
    /// The main window and tray do not display snapshot history. An unmounted
    /// backup drive should never delay their startup or background refreshes.
    #[serde(default)]
    compact: bool,
}

/// `GET /api/system/info` (Authenticated).
pub async fn system_info(
    rbac: RbacContext,
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<SystemInfoQuery>,
) -> Result<Json<SystemInfoResponse>, AppError> {
    let is_admin = rbac.auth.user.role == Role::Admin;
    let scope = rbac.scope;
    let default_paths = state.default_paths.clone();
    let (settings, asset_count, folder_count, has_locations) = state
        .db
        .read(move |conn| {
            let settings = repo::settings::load_app_settings(conn, &default_paths)?;
            let asset_count = repo::assets::count_active_assets(conn, &scope)?;
            let folder_count = if is_admin {
                repo::folders::count_folders(conn)?
            } else {
                repo::folders::list_folders(conn, &scope)?.len() as u64
            };
            let has_locations = repo::insights::library_has_locations(conn, &scope)?;
            Ok((settings, asset_count, folder_count, has_locations))
        })
        .await?;

    let last_backup = if is_admin && !query.compact {
        let backup_dir = PathBuf::from(&settings.backup_dir);
        tokio::task::spawn_blocking(move || {
            list_backup_snapshots(&backup_dir).ok()?.into_iter().next()
        })
        .await
        .map_err(|e| AppError::internal(format!("Failed to inspect backups: {e}")))?
    } else {
        None
    };

    // Adapter enumeration and mDNS reconfiguration can both wait on the OS.
    // Take one consistent snapshot, releasing the mDNS lock before enumeration.
    let (mdns_enabled, mdns_active, mdns_url, hostname, lan_urls) = if is_admin {
        let host = state.clone();
        tokio::task::spawn_blocking(move || {
            let (enabled, active, url, listener) = {
                let mdns = host.mdns.lock();
                (
                    mdns.is_enabled(),
                    mdns.is_active(),
                    mdns.mdns_url(),
                    mdns.listener(),
                )
            };
            let name = System::host_name().unwrap_or_else(|| "localhost".to_string());
            (enabled, active, url, name, lan_urls_for_listener(listener))
        })
        .await
        .map_err(|e| AppError::internal(format!("Failed to read local network status: {e}")))?
    } else {
        Default::default()
    };
    let power = if is_admin {
        *state.power_rx.borrow()
    } else {
        PowerState::default()
    };
    let throttle = if is_admin {
        state.throttle_rx.borrow().clone()
    } else {
        ThrottleStatus::default()
    };
    let tailscale_url = if !is_admin {
        None
    } else if query.compact {
        state
            .tailscale
            .compact_status(state.bound_port, &state.ws_tx, &state.shutdown_token)
            .and_then(|status| status.https_url)
    } else {
        state
            .tailscale
            .cached_or_refresh_status(state.bound_port)
            .await
            .https_url
    };
    let hardware = if is_admin {
        state.hardware.clone()
    } else {
        HardwareInfo {
            total_ram_bytes: 0,
            cpu_cores: 0,
            recommended_vision_tier: truongphoto_core::AiTier::Tier1,
            recommended_chat_tier: truongphoto_core::ChatTier::Tier1,
        }
    };

    Ok(Json(SystemInfoResponse {
        version: APP_VERSION,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        hostname,
        port: if is_admin { state.bound_port } else { 0 },
        lan_urls,
        mdns_enabled,
        mdns_active,
        mdns_url,
        desktop_pin_lock: if is_admin {
            settings.desktop_pin_lock
        } else {
            false
        },
        hardware,
        stats: LibraryStats {
            asset_count,
            folder_count,
            db_size_bytes: if is_admin {
                state.database_bytes(query.compact).await
            } else {
                0
            },
            has_locations,
        },
        power,
        last_backup,
        backup_error: if is_admin {
            crate::backup_scheduler::LAST_SCHEDULED_BACKUP_ERROR
                .lock()
                .clone()
        } else {
            None
        },
        throttle,
        tailscale_url,
    }))
}

pub(crate) fn collect_lan_urls(state: &AppState) -> Vec<String> {
    let listener = state.mdns.lock().listener();
    lan_urls_for_listener(listener)
}

fn lan_urls_for_listener(listener: SocketAddr) -> Vec<String> {
    let port = listener.port();
    let bound = listener.ip().to_canonical();
    if bound.is_loopback() {
        return Vec::new();
    }
    // A specific bind is already the complete set of reachable addresses.
    // Do not suggest the PC's other network adapters in Settings or Share.
    if !bound.is_unspecified() {
        if matches!(bound, IpAddr::V4(ip) if ip.is_link_local())
            || matches!(bound, IpAddr::V6(ip) if ip.is_unicast_link_local())
        {
            return Vec::new();
        }
        return vec![format!("http://{}", SocketAddr::new(bound, port))];
    }
    let Ok(ifaces) = local_ip_address::list_afinet_netifas() else {
        return Vec::new();
    };

    let mut urls = BTreeSet::new();
    for (_name, ip) in ifaces {
        if let IpAddr::V4(v4) = ip {
            if !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified() {
                urls.insert(format!("http://{v4}:{port}"));
            }
        }
    }
    urls.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_suggestions_honor_the_http_listener() {
        let urls = |addr: &str| lan_urls_for_listener(addr.parse().unwrap());
        assert!(urls("127.0.0.1:7441").is_empty());
        assert!(urls("[::1]:7441").is_empty());
        assert!(urls("[::ffff:127.0.0.1]:7441").is_empty());
        assert!(urls("169.254.10.3:7441").is_empty());
        assert_eq!(urls("192.0.2.4:7441"), ["http://192.0.2.4:7441"]);
        assert_eq!(urls("[2001:db8::2]:7441"), ["http://[2001:db8::2]:7441"]);
    }
}
