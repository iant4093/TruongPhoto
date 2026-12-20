//! TruongPhoto's own pages load from its photo server on 127.0.0.1 (the main window and the tray
//! page alike), so these helpers say which addresses a window may open, where the tray page is,
//! and copy the server's address from the tray menu.

use tauri::{AppHandle, Manager, WebviewUrl};
use truongphoto_core::config::DEFAULT_PORT;

use crate::commands::DesktopAppState;

/// Returns `true` when `url` is allowed to load inside the desktop main or tray WebViews.
pub fn is_allowed_navigation_url(url: &tauri::Url, bound_port: u16) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let port = url.port_or_known_default();
    if bound_port != 0 && host == "127.0.0.1" && port == Some(bound_port) {
        return true;
    }
    #[cfg(debug_assertions)]
    if host == "localhost" && port == Some(1420) {
        return true;
    }
    false
}

pub(crate) fn bound_port_for_app(app: &AppHandle) -> u16 {
    app.try_state::<DesktopAppState>()
        .map(|s| s.bound_port)
        .filter(|&p| p != 0)
        .unwrap_or(DEFAULT_PORT)
}

pub(crate) fn local_url_for_app(app: &AppHandle) -> String {
    if let Some(state) = app.try_state::<DesktopAppState>() {
        return state.bootstrap.api_base_url.clone();
    }
    format!("http://127.0.0.1:{}", bound_port_for_app(app))
}

pub(crate) fn popover_url(bound_port: u16) -> WebviewUrl {
    #[cfg(debug_assertions)]
    let raw = {
        let _ = bound_port;
        "http://localhost:1420/tray.html".to_string()
    };
    #[cfg(not(debug_assertions))]
    let raw = format!("http://127.0.0.1:{bound_port}/tray.html");

    WebviewUrl::External(raw.parse().expect("valid tray popover URL"))
}

pub(crate) fn copy_text_to_clipboard(text: String) {
    let _ = std::thread::Builder::new()
        .name("tp-clipboard".into())
        .spawn(move || {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::ffi::OsStrExt;
                use windows::Win32::Foundation::{GlobalFree, HANDLE};
                use windows::Win32::System::DataExchange::{
                    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
                };
                use windows::Win32::System::Memory::{
                    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
                };
                const CF_UNICODETEXT: u32 = 13;

                let wide: Vec<u16> = std::ffi::OsStr::new(&text)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let byte_len = wide.len() * std::mem::size_of::<u16>();

                for attempt in 0..3 {
                    // SAFETY: Standard Win32 clipboard sequence with owned HGLOBAL memory.
                    let opened = unsafe { OpenClipboard(None) }.is_ok();
                    if !opened {
                        if attempt < 2 {
                            std::thread::sleep(std::time::Duration::from_millis(30));
                        }
                        continue;
                    }
                    unsafe {
                        let _ = EmptyClipboard();
                        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                            let ptr = GlobalLock(hmem) as *mut u16;
                            if !ptr.is_null() {
                                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                                let _ = GlobalUnlock(hmem);
                                if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_err() {
                                    let _ = GlobalFree(Some(hmem));
                                }
                            } else {
                                let _ = GlobalFree(Some(hmem));
                            }
                        }
                        let _ = CloseClipboard();
                    }
                    break;
                }
            }

            #[cfg(not(target_os = "windows"))]
            {
                use std::io::Write;
                use std::process::{Command, Stdio};

                #[cfg(target_os = "macos")]
                let mut cmd = Command::new("pbcopy");

                #[cfg(not(target_os = "macos"))]
                let mut cmd = {
                    let mut c = Command::new("xclip");
                    c.args(["-selection", "clipboard"]);
                    c
                };

                if let Ok(mut child) = cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_guard_allows_only_bound_loopback_and_dev_origin() {
        let parse = |s: &str| tauri::Url::parse(s).unwrap();

        assert!(is_allowed_navigation_url(
            &parse("http://127.0.0.1:38420/"),
            38420
        ));
        assert!(is_allowed_navigation_url(
            &parse("http://127.0.0.1:38420/tray.html?tab=1"),
            38420
        ));

        assert!(!is_allowed_navigation_url(
            &parse("http://127.0.0.1:38421/"),
            38420
        ));
        assert!(!is_allowed_navigation_url(
            &parse("http://127.0.0.1:38420/"),
            0
        ));
        assert!(!is_allowed_navigation_url(
            &parse("https://127.0.0.1:38420/"),
            38420
        ));
        assert!(!is_allowed_navigation_url(
            &parse("http://192.168.1.42:38420/"),
            38420
        ));
        assert!(!is_allowed_navigation_url(
            &parse("https://evil.example.com/"),
            38420
        ));
        assert!(!is_allowed_navigation_url(
            &parse("tauri://localhost/index.html"),
            38420
        ));
        assert!(!is_allowed_navigation_url(
            &parse("file:///etc/passwd"),
            38420
        ));

        let dev_url = parse("http://localhost:1420/tray.html");
        assert_eq!(
            is_allowed_navigation_url(&dev_url, 38420),
            cfg!(debug_assertions)
        );
        assert!(!is_allowed_navigation_url(
            &parse("http://localhost:9999/tray.html"),
            38420
        ));
    }
}
