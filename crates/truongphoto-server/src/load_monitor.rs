use crate::state::AppState;
use std::sync::Arc;
use std::time::Duration;
use sysinfo::System;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use truongphoto_core::{AppSettings, PowerState, ThrottleStatus, WsServerEvent};
use truongphoto_db::repo;

const LOAD_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Computes unified sleep, battery, full-screen and high-CPU throttle state with priority:
/// `sleep` > `battery` > `fullscreen` > `high_cpu` > inactive. `fullscreen` means a full-screen
/// game, video or presentation has the screen (Windows only).
pub fn compute_throttle_status(
    power: &PowerState,
    cpu_usage_percent: f32,
    pause_on_battery: bool,
    cpu_throttle_percent: u8,
    fullscreen: bool,
) -> ThrottleStatus {
    let clamped_cpu = if cpu_usage_percent.is_finite() {
        cpu_usage_percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let threshold = f32::from(cpu_throttle_percent.clamp(30, 100));

    let reason = if power.sleeping {
        Some("sleep".to_string())
    } else if power.on_battery && pause_on_battery {
        Some("battery".to_string())
    } else if fullscreen {
        Some("fullscreen".to_string())
    } else if clamped_cpu >= threshold {
        Some("high_cpu".to_string())
    } else {
        None
    };

    ThrottleStatus {
        active: reason.is_some(),
        reason,
        cpu_usage_percent: clamped_cpu,
        on_battery: power.on_battery,
    }
}

/// Spawns the 5-second CPU & power load monitor publishing `ThrottleStatus`
/// and broadcasting `WsServerEvent::ThrottleStateChanged` on state/reason transitions.
pub fn spawn_load_monitor(
    state: Arc<AppState>,
    shutdown_token: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        // A prompt can arrive before the first five-second CPU sample.
        sys.refresh_memory();
        state
            .resources
            .available
            .store(sys.available_memory(), std::sync::atomic::Ordering::Relaxed);

        let mut interval = tokio::time::interval(LOAD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip immediate t=0 tick so first CPU sample has a baseline window.
        interval.tick().await;

        let mut power_rx = state.power_rx.clone();
        let mut last_cpu: f32 = 0.0;
        let mut fullscreen = false;

        loop {
            let refresh_cpu = tokio::select! {
                _ = shutdown_token.cancelled() => break,
                _ = interval.tick() => true,
                changed = power_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    false
                }
            };

            if refresh_cpu {
                crate::ai::gaming::poll(&state).await;
                sys.refresh_cpu_usage();
                last_cpu = sys.global_cpu_usage();
                sys.refresh_memory();
                // Leave headroom for foreground apps. Hysteresis avoids restarting
                // a large model repeatedly at the threshold.
                let pressure = &state.resources.pressure;
                let old = pressure.load(std::sync::atomic::Ordering::Relaxed);
                let avail = sys.available_memory();
                state
                    .resources
                    .available
                    .store(avail, std::sync::atomic::Ordering::Relaxed);
                // Avoid waking a discrete GPU just because a tray process is
                // running. An open resources panel explicitly requests details.
                let gaming = state.resources.gaming();
                let demand = state
                    .resources
                    .gpu_requested
                    .load(std::sync::atomic::Ordering::Relaxed)
                    || state.ai.pipeline().chat.is_loaded()
                    || state.ai.pipeline().chat.runtime_info().loading
                    || state.ai.pipeline().ort.cached_session_count() > 0;
                state.resources.sample_gpu(demand, 20).await;
                let (reserve, gpu_reserve) = {
                    let policy = state.resources.policy.read();
                    (
                        policy.ram_reserve(sys.total_memory()),
                        policy.vram_reserve(),
                    )
                };
                let vram_low = state
                    .resources
                    .gpu
                    .read()
                    .is_some_and(|m| m.free < gpu_reserve + if old { 512 << 20 } else { 0 });
                let low = vram_low
                    || (avail > 0
                        && avail < reserve + if old { (reserve / 2).min(2 << 30) } else { 0 });
                pressure.store(low, std::sync::atomic::Ordering::Relaxed);
                if (low || gaming) && state.resources.constrained() {
                    if low && !gaming && !old {
                        state.resources.interrupt_analysis();
                    }
                    // The first sweep can skip an active session. Revisit it
                    // once the in-flight operation releases its lock, even
                    // when the normal idle timeout is disabled.
                    if state.ai.pipeline().ort.cached_session_count() > 0
                        || state.ai.has_idle_vision_index()
                    {
                        let ai = state.ai.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            ai.release_idle_vision();
                            ai.pipeline()
                                .ort
                                .evict_idle_sessions(Duration::from_millis(1))
                        })
                        .await;
                    }
                }
                fullscreen = truongphoto_core::process::fullscreen_app_running();
            }

            let power = *power_rx.borrow_and_update();
            let default_paths = state.default_paths.clone();
            let settings = state
                .db
                .read(move |conn| repo::settings::load_app_settings(conn, &default_paths))
                .await
                .unwrap_or_else(|_| AppSettings::from_paths(&state.default_paths));

            let next = compute_throttle_status(
                &power,
                last_cpu,
                settings.pause_on_battery,
                settings.cpu_throttle_percent,
                fullscreen,
            );

            let mut transition = false;
            // Keep the latest CPU reading, but only wake listeners (the AI worker and scanner
            // re-check their queues on every wake) when the throttle state actually changes.
            state.throttle_tx.send_if_modified(|current| {
                transition = current.active != next.active || current.reason != next.reason;
                let notify = transition || current.on_battery != next.on_battery;
                *current = next.clone();
                notify
            });

            if transition {
                let _ = state
                    .ws_tx
                    .send(WsServerEvent::ThrottleStateChanged { throttle: next });
            }
        }
    })
}
