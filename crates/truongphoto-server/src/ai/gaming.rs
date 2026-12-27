//! Opt-in foreground game detection. A manual mode always wins, and a
//! transient loss of focus must not restart indexing in the middle of play.
use super::resources::Policy;
use crate::state::AppState;
use std::sync::{atomic::Ordering, Arc};

#[derive(Default)]
pub struct GameState {
    misses: u8,
    dismissed: bool,
}
impl GameState {
    pub fn dismiss(&mut self) {
        self.dismissed = true;
        self.misses = 0;
    }
    fn sample(&mut self, playing: bool, active: bool, resume: bool) -> bool {
        if playing {
            self.misses = 0;
            return !self.dismissed;
        }
        self.misses = self.misses.saturating_add(1);
        if self.misses >= 3 {
            self.dismissed = false;
        }
        active && (!resume || self.misses < 3)
    }
}

#[cfg(windows)]
fn foreground(policy: &Policy) -> Option<bool> {
    use std::ffi::c_void;
    #[link(name = "shell32")]
    extern "system" {
        fn SHQueryUserNotificationState(state: *mut i32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
        fn GetWindowThreadProcessId(window: *mut c_void, pid: *mut u32) -> u32;
    }
    // SAFETY: these OS queries only write into local integers. The window
    // handle is borrowed, passed straight back to User32 and never retained.
    let pid = unsafe {
        let mut state = 0;
        if SHQueryUserNotificationState(&mut state) >= 0 && state == 3 {
            // QUNS_RUNNING_D3D_FULL_SCREEN
            return Some(true);
        }
        if policy.game_apps.is_empty() {
            return Some(false);
        }
        let win = GetForegroundWindow();
        let mut pid = 0;
        if win.is_null() || GetWindowThreadProcessId(win, &mut pid) == 0 || pid == 0 {
            return None;
        }
        pid
    };
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    let process = sys.process(pid)?;
    let filename = process
        .exe()
        .and_then(|p| p.file_name())
        .unwrap_or_else(|| process.name())
        .to_string_lossy();
    Some(
        policy
            .game_apps
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&filename)),
    )
}
#[cfg(not(windows))]
fn foreground(_: &Policy) -> Option<bool> {
    None
}

pub async fn poll(state: &Arc<AppState>) {
    let policy = state.resources.policy.read().clone();
    if !cfg!(windows) || !policy.auto_gaming || policy.gaming() {
        return;
    }
    let check = policy.clone();
    let Ok(Some(playing)) = tokio::task::spawn_blocking(move || foreground(&check)).await else {
        return;
    };
    let _lock = state.resources.config_lock.lock().await;
    if *state.resources.policy.read() != policy {
        return;
    }
    let active = state.resources.automatic.load(Ordering::Acquire);
    let next = state
        .resources
        .game
        .lock()
        .sample(playing, active, policy.auto_resume);
    if next == active {
        return;
    }
    state.resources.automatic.store(next, Ordering::Release);
    if next {
        if let Err(e) = crate::routes::chat::release(state, false).await {
            tracing::warn!(error=?e,"Could not fully release AI on game start");
        }
    } else {
        state.ai.notify_work();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transient_focus_change_and_explicit_overrides() {
        let mut g = GameState::default();
        assert!(g.sample(true, false, true));
        assert!(g.sample(false, true, true));
        assert!(g.sample(true, true, true));
        assert!(g.sample(false, true, true));
        assert!(g.sample(false, true, true));
        assert!(!g.sample(false, true, true));
        assert!(g.sample(true, false, false));
        for _ in 0..5 {
            assert!(g.sample(false, true, false));
        }
        g.dismiss();
        assert!(!g.sample(true, false, true));
        for _ in 0..3 {
            assert!(!g.sample(false, false, true));
        }
        assert!(g.sample(true, false, true));
    }
}
