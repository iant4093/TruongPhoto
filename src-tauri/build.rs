// src-tauri/build.rs

/// Every app command registered in `tauri::generate_handler!`. Declaring them in an app
/// ACL manifest makes Tauri ACL-check custom commands so only windows granted `allow-<command>`
/// in `capabilities/` (`main` and `tray-popover`) can invoke them.
const APP_COMMANDS: &[&str] = &[
    "settings_all",
    "settings_set",
    "get_theme",
    "set_theme",
    "log_error",
    "recent_errors",
    "request_quit",
    "about_info",
    "open_data_folder",
    "open_release_notes",
    "take_version_change",
    "get_desktop_bootstrap",
    "get_power_state",
    "show_main_window",
    "quit_app",
    "check_update_feed",
    "install_native_update",
    "get_auto_update",
    "set_auto_update",
    "set_auto_update_busy",
];

fn attributes() -> tauri_build::Attributes {
    tauri_build::Attributes::new()
        .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS))
}

fn main() {
    tauri_build::try_build(attributes()).expect("failed to run tauri-build");
}
