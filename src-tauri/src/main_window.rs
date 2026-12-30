//! The main window and the standard plugins, the same in every desktop app.
//!
//! - Plugins: one running copy (first, so a second launch only focuses the window), shell,
//!   dialog, start at login (`--autostart`), the updater and window size/position memory.
//! - Window: dark, centered, 51 px title bar drawn by the app. Mac: native traffic lights over
//!   the title bar at (20, 22). Windows: no system frame (the app's `WindowControls.tsx`).
//! - Closing hides the window (the app keeps running in the tray); leaving full screen first on
//!   Mac so the empty full-screen Space closes too. Its size is saved at once, since an update or a
//!   shutdown can end the app without an exit event.
//! - Start: hidden when started at login or after an automatic update while hidden; shown
//!   without focus after an automatic update while open; shown and focused otherwise.
//!
//! ```rust,ignore
//! let builder = main_window::with_standard_plugins(tauri::Builder::default(), |app, args| {
//!     // a second launch: anything the app reads from its arguments, then
//!     main_window::show(app);
//! });
//! builder.setup(|app| {
//!     let relaunch = updater::take_post_update_marker(&home.root);
//!     let window = main_window::build(app.handle(), &main_window::Spec {
//!         title: "TruongX", size: (1080.0, 720.0), min_size: (820.0, 560.0),
//!     })?;
//!     main_window::open_on_start(&window, relaunch);
//!     Ok(())
//! })
//! // and in app.run: main_window::on_run_event(app, &event);
//! ```
//! Apps with an extra start flag of their own keep it alongside `AUTOSTART_ARG`.

use tauri::{AppHandle, Emitter, Manager, RunEvent, Runtime, WebviewWindow, Wry};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

use crate::updater::Relaunch;

/// The argument the login item starts the app with: it starts hidden in the tray.
pub const AUTOSTART_ARG: &str = "--autostart";

/// What the window-state plugin remembers. Full screen is left out on purpose: reopening into a
/// full-screen Space surprises people.
pub const WINDOW_STATE: StateFlags = StateFlags::SIZE
    .union(StateFlags::POSITION)
    .union(StateFlags::MAXIMIZED);

pub struct Spec {
    pub title: &'static str,
    pub size: (f64, f64),
    pub min_size: (f64, f64),
}

/// Adds the plugins every app uses. `on_second_launch` runs when the app is started again while
/// it runs (Dock, Start menu, a file opened with it); it gets the new copy's arguments.
pub fn with_standard_plugins<F>(
    builder: tauri::Builder<Wry>,
    on_second_launch: F,
) -> tauri::Builder<Wry>
where
    F: Fn(&AppHandle, Vec<String>) + Send + Sync + 'static,
{
    builder
        .plugin(tauri_plugin_single_instance::init(
            move |app, args, _cwd| {
                if args.iter().any(|a| a == AUTOSTART_ARG) {
                    return;
                }
                on_second_launch(app, args);
            },
        ))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE)
                .with_filter(|label| label == "main")
                .build(),
        )
}

pub const DEFAULT_MIN_SIZE: (f64, f64) = (980., 640.);

fn fit_axis(origin: i32, length: u32, position: i32, size: u32) -> (i32, u32) {
    let size = size.min(length);
    let last = origin.saturating_add_unsigned(length - size);
    (position.clamp(origin, last), size)
}

/// Window state can come from a larger monitor or a different DPI. Fit
/// the restored frame into the work area, leaving taskbars and docks usable.
fn fit_to_screen<R: Runtime>(window: &WebviewWindow<R>) -> tauri::Result<()> {
    if window.is_maximized()? || window.is_fullscreen()? || window.is_minimized()? {
        return Ok(());
    }
    let monitor = match window.current_monitor()? {
        Some(monitor) => monitor,
        None => match window.primary_monitor()? {
            Some(monitor) => monitor,
            None => return Ok(()),
        },
    };
    let area = monitor.work_area();
    if area.size.width == 0 || area.size.height == 0 {
        return Ok(());
    }

    let physical = window.outer_size()?;
    let pos = window.outer_position()?;
    let (x, width) = fit_axis(area.position.x, area.size.width, pos.x, physical.width);
    let (y, height) = fit_axis(area.position.y, area.size.height, pos.y, physical.height);
    let target = tauri::PhysicalPosition::new(x, y);
    if target != pos {
        window.set_position(target)?;
    }
    if (width, height) != (physical.width, physical.height) {
        // set_size expects the content size. The macOS overlay includes
        // the title bar in inner_size, but not in the restorable size.
        #[cfg(target_os = "macos")]
        let frame = (
            0,
            window
                .inner_position()?
                .y
                .saturating_sub(window.outer_position()?.y)
                .max(0) as u32,
        );
        #[cfg(not(target_os = "macos"))]
        let frame = {
            let inner = window.inner_size()?;
            (
                physical.width.saturating_sub(inner.width),
                physical.height.saturating_sub(inner.height),
            )
        };
        let client = tauri::PhysicalSize::new(
            width.saturating_sub(frame.0).max(1),
            height.saturating_sub(frame.1).max(1),
        );
        let normal = tauri::LogicalSize::new(DEFAULT_MIN_SIZE.0, DEFAULT_MIN_SIZE.1)
            .to_physical::<u32>(monitor.scale_factor());
        if normal.width > client.width || normal.height > client.height {
            window.set_min_size(Some(tauri::PhysicalSize::new(
                normal.width.min(client.width),
                normal.height.min(client.height),
            )))?;
        }
        window.set_size(client)?;
        window.set_position(target)?;
    }
    Ok(())
}

/// Keep transfers and scripts running when minimized or in the tray. WebView2 can reclaim
/// memory without suspending the page, but won't reset its target on show.
#[cfg(target_os = "windows")]
fn set_memory_target<R: Runtime>(window: &WebviewWindow<R>, hidden: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows::core::Interface;

    let _ = window.with_webview(move |view| {
        // SAFETY: with_webview runs on the owning UI thread. Both COM
        // interfaces stay inside this callback and belong to the live view.
        let Ok(webview) = (unsafe { view.controller().CoreWebView2() }) else {
            return;
        };
        // Older runtimes lack this hint. Hiding and showing still work.
        let Ok(memory) = webview.cast::<ICoreWebView2_19>() else {
            return;
        };
        let target = if hidden {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        // SAFETY: Same UI thread and lifetime as the controller above.
        let _ = unsafe { memory.SetMemoryUsageTargetLevel(target) };
    });
}

/// Windows can minimize via the taskbar or Win+D without the caption
/// button or the close-to-tray handler. Restore the normal target even
/// when the window comes back without taking focus.
#[cfg(target_os = "windows")]
pub(crate) fn track_minimized(window: &WebviewWindow, on_hide: fn(&WebviewWindow)) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let minimized = AtomicBool::new(false);
    let win = window.clone();
    window.on_window_event(move |event| {
        if !matches!(event, tauri::WindowEvent::Resized(_)) {
            return;
        }
        let Ok(now) = win.is_minimized() else {
            return;
        };
        // Dragging a window edge fires many resize events. Only tell
        // WebView2 about transitions. A hidden window stays on Low.
        if minimized.swap(now, Ordering::Relaxed) != now
            && (now || win.is_visible().unwrap_or(true))
        {
            if now {
                on_hide(&win);
            }
            set_memory_target(&win, now);
        }
    });
}

fn hide_main_window(window: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    if window.hide().is_ok() {
        set_memory_target(window, true);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window.hide();
}

/// Shows and focuses the main window (and, on Mac, brings the app forward).
pub fn show<R: Runtime>(app: &AppHandle<R>) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        #[cfg(target_os = "windows")]
        set_memory_target(&window, false);
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        if !window.is_visible().unwrap_or(false) {
            let _ = fit_to_screen(&window);
        }
        let _ = window.show();
        let _ = window.set_focus();
        let _ = window.emit("main-window-shown", ());
    }
}

/// Builds the main window hidden, with the standard look and close behavior.
pub fn build(app: &AppHandle, spec: &Spec) -> tauri::Result<WebviewWindow> {
    let builder =
        tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
            .title(spec.title)
            .visible(false)
            .inner_size(spec.size.0, spec.size.1)
            .min_inner_size(spec.min_size.0, spec.min_size.1)
            .decorations(!cfg!(target_os = "windows"))
            .transparent(cfg!(target_os = "windows"))
            .shadow(true)
            .center()
            .theme(Some(tauri::Theme::Dark));
    #[cfg(target_os = "macos")]
    let builder = builder
        .background_color(tauri::window::Color(0x20, 0x20, 0x20, 0xFF))
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(20.0, 22.0));

    let window = builder.build()?;
    let win = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            hide_to_tray(&win);
        }
    });
    Ok(window)
}

/// What the close button does: save the size, leave full screen on Mac, hide.
pub fn hide_to_tray(window: &WebviewWindow) {
    // Lets the page stop video sound; a hidden window on Windows still reports itself visible.
    let _ = window.emit("main-window-hidden", ());
    let fullscreen = window.is_fullscreen().unwrap_or(false);
    if !fullscreen {
        let _ = window.app_handle().save_window_state(WINDOW_STATE);
    }
    #[cfg(target_os = "macos")]
    if fullscreen {
        let _ = window.set_fullscreen(false);
        // Wait for the full-screen Space to close before hiding the window.
        let later = window.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(650));
            let _ = later.hide();
        });
        return;
    }
    hide_main_window(window);
}

/// Whether this start should stay in the tray: started at login, or reopened hidden by an
/// automatic update. An update the user started always opens the window.
pub fn starts_hidden(relaunch: Option<Relaunch>) -> bool {
    match relaunch {
        Some(Relaunch::Hidden) => true,
        Some(_) => false,
        None => std::env::args().any(|arg| arg == AUTOSTART_ARG),
    }
}

/// Opens the window the way this start calls for (see [`starts_hidden`]).
pub fn open_on_start(window: &WebviewWindow, relaunch: Option<Relaunch>) {
    if starts_hidden(relaunch) {
        hide_main_window(window);
    } else if relaunch == Some(Relaunch::Background) {
        let _ = fit_to_screen(window);
        let _ = window.show();
    } else {
        show(window.app_handle());
    }
}

/// Standard run-loop handling: on Mac a Dock click with no window open shows the main window.
pub fn on_run_event(app: &AppHandle, event: &RunEvent) {
    #[cfg(target_os = "macos")]
    if let RunEvent::Reopen {
        has_visible_windows,
        ..
    } = event
    {
        if !has_visible_windows {
            show(app);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_positions_respect_the_work_area_and_negative_coordinates() {
        assert_eq!(fit_axis(40, 720, 120, 820), (40, 720));
        assert_eq!(fit_axis(-1440, 1440, -64, 1100), (-1100, 1100));
        assert_eq!(fit_axis(-1440, 1440, -1500, 1100), (-1440, 1100));
        assert_eq!(fit_axis(-1440, 1440, -1360, 1100), (-1360, 1100));
        assert_eq!(fit_axis(0, 1920, 180, 1280), (180, 1280));
        assert_eq!(fit_axis(0, 1920, i32::MAX, u32::MAX), (0, 1920));
    }

    #[test]
    fn update_relaunch_decides_over_login_start() {
        assert!(starts_hidden(Some(Relaunch::Hidden)));
        assert!(!starts_hidden(Some(Relaunch::Open)));
        assert!(!starts_hidden(Some(Relaunch::Background)));
    }
}
