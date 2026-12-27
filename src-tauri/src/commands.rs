//! Native-only Tauri v2 IPC commands and managed desktop state.
//!
//! All library, auth, folder, and settings operations flow over the embedded Axum REST/WS API.
//! Tauri IPC exposes only the six native desktop commands listed in `build.rs`.

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};
use truongphoto_core::models::{DesktopBootstrapInfo, PowerState};

/// Tauri-managed runtime state backing the native IPC commands and tray helpers.
pub struct DesktopAppState {
    pub bootstrap: DesktopBootstrapInfo,
    pub bound_port: u16,
    pub power_rx: watch::Receiver<PowerState>,
    pub shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl DesktopAppState {
    /// Creates a new [`DesktopAppState`] with an optional one-shot graceful shutdown trigger.
    pub fn new(
        bootstrap: DesktopBootstrapInfo,
        bound_port: u16,
        power_rx: watch::Receiver<PowerState>,
        shutdown_tx: Option<oneshot::Sender<()>>,
    ) -> Self {
        Self {
            bootstrap,
            bound_port,
            power_rx,
            shutdown_tx: Mutex::new(shutdown_tx),
        }
    }

    /// Fires the one-shot shutdown signal if it has not already been consumed.
    pub fn trigger_shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
    }
}

/// Returns the ephemeral loopback URL, desktop bootstrap token, port, and platform metadata.
#[tauri::command]
pub fn get_desktop_bootstrap(state: tauri::State<'_, DesktopAppState>) -> DesktopBootstrapInfo {
    state.bootstrap.clone()
}

/// Returns the latest OS sleep, display, session lock, and battery state.
#[tauri::command]
pub fn get_power_state(state: tauri::State<'_, DesktopAppState>) -> PowerState {
    *state.power_rx.borrow()
}

/// Unminimizes, shows, and focuses the main desktop window.
#[tauri::command]
pub fn show_main_window(app: tauri::AppHandle) {
    crate::main_window::show(&app);
}

/// Quits (the mini view's Quit), first asking while photos upload or import.
#[tauri::command]
pub fn quit_app(app: tauri::AppHandle) {
    crate::quit::ask_to_quit(&app);
}

/// Downloads and installs a signed desktop update while guaranteeing graceful embedded server
/// and SQLite WAL shutdown before Windows NSIS (or macOS/Linux relaunch) terminates the process.
#[tauri::command]
pub async fn install_native_update(app: tauri::AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

/// Held while an install runs, from Settings or automatic, so two never overlap.
struct InstallLock;

static INSTALLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl InstallLock {
    fn acquire() -> Option<Self> {
        use std::sync::atomic::Ordering;
        INSTALLING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        INSTALLING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Opting out while the installer downloads must also prevent the restart.
/// The existing busy result postpones the update without recording a failure.
fn require_automatic_updates(enabled: bool) -> Result<(), String> {
    if enabled {
        Ok(())
    } else {
        Err(format!(
            "{}Automatic updates are off",
            crate::auto_update::BUSY_ERROR_PREFIX
        ))
    }
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true).
/// An automatic update checks that it can finish on its own before downloading, checks again
/// that nothing started meanwhile before stopping anything, and reopens the app as it was.
pub(crate) async fn install_update(app: tauri::AppHandle, auto: bool) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tauri::{Emitter, Manager};
    use tauri_plugin_updater::UpdaterExt;

    let _install_lock = InstallLock::acquire().ok_or("An update is already being installed.")?;
    let auto_updater = app
        .try_state::<Arc<crate::auto_update::AutoUpdater>>()
        .map(|s| Arc::clone(s.inner()));
    let require_enabled =
        || require_automatic_updates(auto_updater.as_ref().is_some_and(|au| au.enabled()));
    if auto {
        require_enabled()?;
        crate::auto_update::can_install_unattended(&app)?;
    } else {
        refuse_while_busy(&app).await?;
    }

    let exit_handle = app.clone();
    // Set once the embedded server and database have been stopped for the installer.
    let stopped_for_install = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped_flag = Arc::clone(&stopped_for_install);
    let updater = app
        .updater_builder()
        .on_before_exit(move || {
            stopped_flag.store(true, Ordering::SeqCst);
            save_window_size(&exit_handle);
            if let Some(coord) = exit_handle.try_state::<crate::ShutdownCoordinator>() {
                coord.shutdown_blocking();
            }
            exit_handle.cleanup_before_exit();
        })
        .build()
        .map_err(|e| format!("Updater unavailable: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Failed to check for updates: {e}"))?
    else {
        return Err("No update available.".to_string());
    };

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let finish_app = app.clone();
    let dl_counter = Arc::clone(&downloaded);
    let emit_counter = Arc::clone(&last_emitted);

    // Download and verify first: a failed download leaves the app running as it was.
    let bytes = update
        .download(
            move |chunk_len, content_length| {
                let total_dl =
                    dl_counter.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let prev = emit_counter.load(Ordering::Relaxed);
                let should_emit = total_dl.saturating_sub(prev) >= 256 * 1024
                    || content_length.is_some_and(|total| total_dl >= total);
                if should_emit {
                    emit_counter.store(total_dl, Ordering::Relaxed);
                    let _ = progress_app.emit(
                        "desktop-update-progress",
                        serde_json::json!({
                            "downloaded": total_dl,
                            "total": content_length,
                            "finished": false,
                        }),
                    );
                }
            },
            move || {
                let _ = finish_app.emit(
                    "desktop-update-progress",
                    serde_json::json!({
                        "downloaded": downloaded.load(Ordering::Relaxed),
                        "total": serde_json::Value::Null,
                        "finished": true,
                    }),
                );
            },
        )
        .await
        .map_err(|e| format!("Failed to download update: {e}"))?;

    let hidden = if auto {
        // Something may have started during the download.
        if let Some(reason) = match &auto_updater {
            Some(au) => au.blocker(&app).await,
            None => None,
        } {
            return Err(format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX));
        }
        require_enabled()?;
        Some(crate::auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        // An upload or import may have started during the download.
        refuse_while_busy(&app).await?;
        None
    };
    // The copy that starts after the install opens the way this update asks
    // (`updater::take_post_update_marker` reads it from the TruongPhoto folder).
    let marker = app
        .try_state::<crate::data_home::DataFolder>()
        .map(|folder| folder.0.join(POST_UPDATE_MARKER));
    if let Some(path) = &marker {
        let contents: &[u8] = match hidden {
            None => b"1",
            Some(false) => b"background",
            Some(true) => b"hidden",
        };
        let _ = std::fs::write(path, contents);
    }

    let version = update.version.clone();
    if let Err(e) = update.install(bytes) {
        if let Some(path) = &marker {
            let _ = std::fs::remove_file(path);
        }
        let error = format!("Failed to install update: {e}");
        // The server and database were already stopped for the installer (which then failed
        // to start, e.g. blocked by antivirus): restart rather than stay open, unusable.
        if stopped_for_install.load(Ordering::SeqCst) {
            // The restart skips the automatic updater's own record of the failure, so note it
            // here; otherwise it would try the same broken install again in a few minutes.
            if auto {
                if let Some(au) = &auto_updater {
                    au.record_failure(&version, &error);
                }
            }
            app.restart();
        }
        return Err(error);
    }

    if let Some(coord) = app.try_state::<crate::ShutdownCoordinator>() {
        coord.shutdown().await;
    }
    save_window_size(&app);
    crate::updater::relaunch_after_update(&app, auto);
}

/// Apply the same server activity checks before and after a manual download.
async fn refuse_while_busy(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    // The manual installer also restarts the window. Preserve any unsent
    // drafts, including those created while the download was in progress.
    if let Some(reason) = app
        .try_state::<std::sync::Arc<crate::auto_update::AutoUpdater>>()
        .and_then(|updater| updater.quit_blocker())
    {
        return Err(format!("Update paused. {reason}."));
    }
    let Some(state) = app
        .try_state::<crate::ShutdownCoordinator>()
        .and_then(|coord| coord.server_state())
    else {
        return Ok(());
    };
    match crate::photo_busy_reason(&state).await {
        Some(reason) => Err(format!(
            "{reason}. Try installing the update again when the library is idle."
        )),
        None => Ok(()),
    }
}

/// Saves the window's size and position now: an update ends the process without the exit
/// event the window-state plugin saves on. Skipped in full screen, as closing the window does.
fn save_window_size(app: &tauri::AppHandle) {
    use tauri::Manager;
    use tauri_plugin_window_state::AppHandleExt;
    let fullscreen = app
        .get_webview_window("main")
        .is_some_and(|w| w.is_fullscreen().unwrap_or(false));
    if !fullscreen {
        let _ = app.save_window_state(crate::main_window::WINDOW_STATE);
    }
}

/// The relaunch marker's name, the same as `updater.rs` reads.
const POST_UPDATE_MARKER: &str = "post_update_relaunch";

#[cfg(test)]
mod update_tests {
    #[test]
    fn opting_out_while_downloading_postpones_installation() {
        assert!(super::require_automatic_updates(true).is_ok());
        let stopped = super::require_automatic_updates(false).unwrap_err();
        assert!(stopped.starts_with(crate::auto_update::BUSY_ERROR_PREFIX));
    }
}
