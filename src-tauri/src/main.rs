#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }
    truongphoto_desktop_lib::run();
}
