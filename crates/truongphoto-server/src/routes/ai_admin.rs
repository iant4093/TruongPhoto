use crate::error::{ApiJson, AppError};
use crate::extractors::RequireAdmin;
use crate::state::AppState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use truongphoto_ai::{
    find_model_spec, is_model_installed, model_dir, AiError, ModelDownloader, MODEL_MANIFEST,
};
use truongphoto_core::{
    AiIndexStateView, AiModelStatus, AiModelView, AiModelsDashboardResponse, JobStatus,
    ReindexAiRequest, ReindexScope, SetAiTierRequest, SetChatTierRequest, UpdateAiSettingsRequest,
    WsServerEvent,
};
use truongphoto_db::repo::{self, analysis::OptionalEngine};

/// `GET /api/admin/ai/models` (RequireAdmin).
pub async fn list_ai_models(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<AiModelsDashboardResponse>, AppError> {
    let (ai_state, db_rows) = state
        .db
        .read(|conn| {
            Ok((
                repo::ai::get_ai_index_state(conn)?,
                repo::ai::list_ai_model_rows(conn)?,
            ))
        })
        .await?;
    let tier = ai_state.active_vision_tier;
    let staging = ai_state.staging_vision_tier;
    let active = state
        .ai
        .pipeline()
        .vision
        .is_tier_available(tier)
        .then_some(tier);
    let generation = state.db.any_generation();
    let suspended = ai_state.paused || state.resources.constrained();
    let queue = {
        // Settings and the inspector can request the dashboard simultaneously.
        // One count covers them both. A suspended worker needs no periodic rescan.
        let mut memo = state.resources.dashboard.lock().await;
        if let Some((_, _, _, _, stats)) = memo.as_ref().filter(|(at, rev, prev, next, _)| {
            *prev == active
                && *next == staging
                && (*rev == generation
                    || at.elapsed() < Duration::from_secs(if suspended { 60 } else { 3 }))
        }) {
            *stats
        } else {
            let stats = state
                .db
                .read(move |db| repo::ai::queue_stats_for_engines(db, active, staging))
                .await?;
            *memo = Some((
                std::time::Instant::now(),
                generation,
                active,
                staging,
                stats,
            ));
            stats
        }
    };

    let row_map: HashMap<String, repo::ai::AiModelRow> = db_rows
        .into_iter()
        .map(|r| (r.model_id.clone(), r))
        .collect();

    let models_dir = state.ai.models_dir();
    let models: Vec<AiModelView> = MODEL_MANIFEST
        .iter()
        .map(|spec| {
            let downloaded = is_model_installed(models_dir, spec);
            let bundled = !downloaded
                && spec.id == crate::routes::map::WORLD_BASEMAP_MODEL_ID
                && truongphoto_core::process::bundled_resource_dirs("maps")
                    .iter()
                    .any(|d| d.join("world-z0-z6.pmtiles").is_file());
            let disk_installed = downloaded || bundled;
            let active_dl = state.ai.downloads.contains(spec.id);

            let (status, bytes_total, bytes_downloaded, error_message, updated_at_ms) =
                if let Some(row) = row_map.get(spec.id) {
                    let effective_status = if active_dl {
                        AiModelStatus::Downloading
                    } else if disk_installed {
                        // Files on disk (or bundled with the installer) win over a stale
                        // failed/interrupted download record.
                        AiModelStatus::Installed
                    } else if matches!(
                        row.status,
                        AiModelStatus::Downloading | AiModelStatus::Installed
                    ) {
                        AiModelStatus::NotInstalled
                    } else {
                        row.status
                    };
                    (
                        effective_status,
                        // Completed rows from older versions stored rough
                        // download estimates. Only live progress overrides the manifest.
                        if active_dl && row.bytes_total > 0 {
                            row.bytes_total
                        } else {
                            spec.approx_bytes
                        },
                        if effective_status == AiModelStatus::Installed {
                            spec.approx_bytes
                        } else {
                            row.bytes_downloaded.min(spec.approx_bytes)
                        },
                        if effective_status == AiModelStatus::Installed {
                            None
                        } else {
                            row.error_message.clone()
                        },
                        row.updated_at_ms,
                    )
                } else if disk_installed {
                    (
                        AiModelStatus::Installed,
                        spec.approx_bytes,
                        spec.approx_bytes,
                        None,
                        0,
                    )
                } else {
                    (AiModelStatus::NotInstalled, spec.approx_bytes, 0, None, 0)
                };

            AiModelView {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                role: spec.role.to_string(),
                license: spec.license.to_string(),
                hf_repo: spec.hf_repo.to_string(),
                tier: spec.tier,
                approx_bytes: spec.approx_bytes,
                status,
                bytes_total,
                bytes_downloaded,
                error_message,
                updated_at_ms,
                bundled,
            }
        })
        .collect();

    let ort_available = state.ai.pipeline().ort.ort_available();
    let ort_ep = state.ai.pipeline().ort.ep_name().to_string();

    Ok(Json(AiModelsDashboardResponse {
        ort_available,
        ort_ep,
        hardware: state.hardware.clone(),
        state: ai_state,
        models,
        queue,
    }))
}

/// `POST /api/admin/ai/models/{id}/download` (RequireAdmin -> `202 Accepted`).
pub async fn download_ai_model(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(model_id): AxumPath<String>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    state
        .resources
        .configure(start_download(state.clone(), model_id))
        .await
}

async fn start_download(
    state: Arc<AppState>,
    model_id: String,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let spec = find_model_spec(&model_id)
        .ok_or_else(|| AppError::not_found(format!("Unknown AI model '{model_id}'.")))?;

    let cancel_token = state.shutdown_token.child_token();
    // Only registration and the initial state write are serialized with
    // removal. The network transfer owns its own lease outside this lock.
    let registration = state.ai.downloads.register(spec.id, cancel_token.clone());
    let Some(lease) = registration else {
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({ "model_id": spec.id, "status": "downloading" })),
        ));
    };

    let local_dir_str = model_dir(state.ai.models_dir(), spec.id)
        .to_string_lossy()
        .into_owned();
    let now_ms = Utc::now().timestamp_millis();
    let row = repo::ai::AiModelRow {
        model_id: spec.id.to_string(),
        status: AiModelStatus::Downloading,
        local_dir: Some(local_dir_str.clone()),
        bytes_total: spec.approx_bytes,
        bytes_downloaded: 0,
        sha256_manifest: None,
        error_message: None,
        updated_at_ms: now_ms,
    };
    state
        .db
        .write(move |conn| repo::ai::upsert_ai_model_row(conn, &row))
        .await?;

    let bg_state = Arc::clone(&state);
    tokio::spawn(async move {
        let _lease = lease;
        run_model_download(bg_state, spec, local_dir_str, cancel_token).await;
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "model_id": spec.id, "status": "downloading" })),
    ))
}

fn pair_ready(dir: &std::path::Path, ids: [&str; 2]) -> bool {
    ids.into_iter()
        .all(|id| find_model_spec(id).is_some_and(|spec| is_model_installed(dir, spec)))
}

fn installed_engine(
    dir: &std::path::Path,
    model: &truongphoto_ai::ModelSpec,
    quality: truongphoto_core::OcrQuality,
) -> Option<OptionalEngine> {
    match model.role {
        "face_detector" | "face_embedder" if pair_ready(dir, ["yunet", "auraface-v1"]) => {
            Some(OptionalEngine::Faces)
        }
        "ocr_det" | "ocr_rec" => {
            let ids = [quality.det_model_id(), quality.rec_model_id()];
            (ids.contains(&model.id) && pair_ready(dir, ids))
                .then_some(OptionalEngine::Text(quality))
        }
        _ => None,
    }
}

async fn run_model_download(
    state: Arc<AppState>,
    spec: &'static truongphoto_ai::ModelSpec,
    local_dir_str: String,
    cancel_token: CancellationToken,
) {
    let downloader = match ModelDownloader::new() {
        Ok(d) => d,
        Err(e) => {
            let now_ms = Utc::now().timestamp_millis();
            let err_row = repo::ai::AiModelRow {
                model_id: spec.id.to_string(),
                status: AiModelStatus::Error,
                local_dir: Some(local_dir_str),
                bytes_total: spec.approx_bytes,
                bytes_downloaded: 0,
                sha256_manifest: None,
                error_message: Some(e.to_string()),
                updated_at_ms: now_ms,
            };
            let _ = state
                .db
                .write(move |conn| repo::ai::upsert_ai_model_row(conn, &err_row))
                .await;
            return;
        }
    };

    let kind = format!("model_download:{}", spec.id);
    let _ = state.ws_tx.send(WsServerEvent::JobProgress {
        job_id: 0,
        kind: kind.clone(),
        status: JobStatus::Running,
        processed: 0,
        total: Some(spec.approx_bytes),
        message: Some(format!("Downloading {}", spec.name)),
    });

    let mut last_emit = Instant::now();
    let models_dir = state.ai.models_dir().to_path_buf();
    let ws_tx = state.ws_tx.clone();
    let db = state.db.clone();
    let kind_for_cb = kind.clone();

    let mut progress_write: Option<tokio::task::JoinHandle<()>> = None;
    let result = downloader
        .download_model(&models_dir, spec, cancel_token, |downloaded, total| {
            if last_emit.elapsed() >= Duration::from_millis(250) {
                last_emit = Instant::now();
                let _ = ws_tx.send(WsServerEvent::JobProgress {
                    job_id: 0,
                    kind: kind_for_cb.clone(),
                    status: JobStatus::Running,
                    processed: downloaded,
                    total: Some(total),
                    message: None,
                });
                // Bound bookkeeping under slow disk I/O. No stale update can
                // overtake the final status or a subsequent download.
                if progress_write
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
                {
                    return;
                }
                let db_clone = db.clone();
                let id_str = spec.id.to_string();
                let now_ms = Utc::now().timestamp_millis();
                progress_write = Some(tokio::spawn(async move {
                    let _ = db_clone
                        .write_bookkeeping(move |conn| {
                            repo::ai::update_ai_model_download_progress(
                                conn, &id_str, downloaded, total, now_ms,
                            )
                        })
                        .await;
                }));
            }
        })
        .await;
    if let Some(task) = progress_write {
        let _ = task.await;
    }

    let now_ms = Utc::now().timestamp_millis();
    match result {
        Ok(manifest) => {
            let manifest_json = serde_json::to_string(&manifest).ok();
            let row = repo::ai::AiModelRow {
                model_id: spec.id.to_string(),
                status: AiModelStatus::Installed,
                local_dir: Some(local_dir_str),
                bytes_total: spec.approx_bytes,
                bytes_downloaded: spec.approx_bytes,
                sha256_manifest: manifest_json,
                error_message: None,
                updated_at_ms: now_ms,
            };
            // A worker with an older availability snapshot must finish before
            // requeueing, or its last stage update can consume the new work.
            let affects_analysis = matches!(
                spec.role,
                "face_detector" | "face_embedder" | "ocr_det" | "ocr_rec"
            ) || spec.role.starts_with("vision_");
            let _worker = if affects_analysis {
                Some(state.ai.worker_lock.lock().await)
            } else {
                None
            };
            let installed_dir = state.ai.models_dir().to_owned();
            let saved = state
                .db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    repo::ai::upsert_ai_model_row(&tx, &row)?;
                    let quality = repo::ai::get_ai_index_state(&tx)?.ocr_quality;
                    let engine = installed_engine(&installed_dir, spec, quality);
                    if let Some(engine) = engine {
                        repo::analysis::requeue_missing(&tx, engine, now_ms)?;
                    }
                    tx.commit()?;
                    Ok(engine.is_some())
                })
                .await;
            let ready = match saved {
                Ok(ready) => ready,
                Err(e) => {
                    tracing::error!(model = spec.id, error = %e, "could not register installed model");
                    let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                        job_id: 0,
                        kind,
                        status: JobStatus::Failed,
                        processed: 0,
                        total: Some(spec.approx_bytes),
                        message: Some(format!(
                            "Downloaded {} but could not update the library. Retry the download.",
                            spec.name
                        )),
                    });
                    return;
                }
            };
            let vision = spec.role.starts_with("vision_");
            if ready || vision {
                state.ai.clear_runtime_caches();
                if vision {
                    *state.ai.vision_requeue.lock() = crate::ai::coordinator::VisionRequeue::Due;
                }
                state.resources.dashboard.lock().await.take();
                state.ai.notify_work();
            } else if spec.role.starts_with("chat_") {
                state.ai.pipeline().chat.clear_cpu_fallback();
            }
            let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                job_id: 0,
                kind,
                status: JobStatus::Completed,
                processed: spec.approx_bytes,
                total: Some(spec.approx_bytes),
                message: Some(format!("Installed {}", spec.name)),
            });
        }
        Err(AiError::Cancelled) => {
            // Removal waits for this writer. Always finish the progress record,
            // even if cancellation arrived before the first file was created.
            let row = repo::ai::AiModelRow {
                model_id: spec.id.to_string(),
                status: AiModelStatus::NotInstalled,
                local_dir: Some(local_dir_str),
                bytes_total: spec.approx_bytes,
                bytes_downloaded: 0,
                sha256_manifest: None,
                error_message: None,
                updated_at_ms: now_ms,
            };
            let _ = state
                .db
                .write(move |conn| repo::ai::upsert_ai_model_row(conn, &row))
                .await;
            let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                job_id: 0,
                kind,
                status: JobStatus::Cancelled,
                processed: 0,
                total: Some(spec.approx_bytes),
                message: None,
            });
        }
        Err(err) => {
            let msg = err.to_string();
            let row = repo::ai::AiModelRow {
                model_id: spec.id.to_string(),
                status: AiModelStatus::Error,
                local_dir: Some(local_dir_str),
                bytes_total: spec.approx_bytes,
                bytes_downloaded: 0,
                sha256_manifest: None,
                error_message: Some(msg.clone()),
                updated_at_ms: now_ms,
            };
            let _ = state
                .db
                .write(move |conn| repo::ai::upsert_ai_model_row(conn, &row))
                .await;
            let _ = state.ws_tx.send(WsServerEvent::JobProgress {
                job_id: 0,
                kind,
                status: JobStatus::Failed,
                processed: 0,
                total: Some(spec.approx_bytes),
                message: Some(msg),
            });
        }
    }
}

/// `POST /api/admin/ai/models/{id}/cancel` (RequireAdmin -> `200 OK`).
pub async fn cancel_ai_model_download(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(model_id): AxumPath<String>,
) -> Result<Json<Value>, AppError> {
    let spec = find_model_spec(&model_id)
        .ok_or_else(|| AppError::not_found(format!("Unknown AI model '{model_id}'.")))?;
    let cancelled = state.ai.downloads.cancel_and_wait(spec.id).await;
    Ok(Json(json!({
        "model_id": spec.id,
        "cancelled": cancelled,
    })))
}

/// `DELETE /api/admin/ai/models/{id}` (RequireAdmin -> `204 No Content`).
pub async fn delete_ai_model(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    AxumPath(model_id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    state
        .resources
        .configure(remove_model(state.clone(), model_id))
        .await
}

async fn remove_model(state: Arc<AppState>, model_id: String) -> Result<StatusCode, AppError> {
    let spec = find_model_spec(&model_id)
        .ok_or_else(|| AppError::not_found(format!("Unknown AI model '{model_id}'.")))?;

    // Serialize removal with new chat requests and ongoing analysis. A
    // starting sidecar can still hold a GGUF open before it reports ready.
    state.ai.downloads.cancel_and_wait(spec.id).await;
    state.resources.interrupt_analysis();
    let _worker = state.ai.worker_lock.lock().await;
    state.resources.stop(None);
    state
        .resources
        .release_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let host = state.clone();
    tokio::task::spawn_blocking(move || {
        host.resources
            .evict_chat(host.ai.pipeline(), Duration::ZERO);
        // Drain any text embedding and prevent search from reopening a model
        // between releasing its sessions and deleting the files on Windows.
        let _drained = host.resources.inference.write();
        host.ai.clear_runtime_caches();
        remove_model_files(&model_dir(host.ai.models_dir(), spec.id))
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))??;

    let id_str = spec.id.to_string();
    state
        .db
        .write(move |conn| repo::ai::delete_ai_model_row(conn, &id_str))
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

fn remove_model_files(dir: &std::path::Path) -> Result<(), AppError> {
    let attempts = if cfg!(windows) { 6 } else { 2 };
    for attempt in 1..=attempts {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if attempt < attempts => std::thread::sleep(Duration::from_millis(80 * attempt)),
            Err(e) => {
                return Err(AppError::internal(format!(
                    "Failed to delete model files: {e}"
                )))
            }
        }
    }
    unreachable!("at least one attempt")
}

/// `POST /api/admin/ai/tier` (RequireAdmin -> `202 Accepted`).
pub async fn set_ai_tier(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<SetAiTierRequest>,
) -> Result<(StatusCode, Json<AiIndexStateView>), AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let target_tier = req.tier;

    state.resources.interrupt_analysis();
    let _guard = state.ai.worker_lock.lock().await;
    let current_state = state.db.read(repo::ai::get_ai_index_state).await?;
    let active_tier = current_state.active_vision_tier;
    let switch_directly = target_tier != active_tier
        && crate::ai::worker::can_switch_vision_tier_directly(&state, active_tier, target_tier)
            .await
            .map_err(|e| AppError::internal(format!("Failed to inspect vision index: {e}")))?;

    let ai_state = if switch_directly {
        // Nothing indexed with the current tier: use the new model right away instead of
        // migrating every photo in the background before faces/OCR can start.
        state
            .db
            .write(move |conn| repo::ai::commit_vision_tier_cutover(conn, target_tier, now_ms))
            .await?
    } else {
        let next_staging = (target_tier != active_tier).then_some(target_tier);
        state
            .db
            .write(move |conn| repo::ai::set_staging_vision_tier(conn, next_staging, now_ms))
            .await?
    };

    state.ai.notify_work();
    let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
        active_vision_tier: ai_state.active_vision_tier,
        staging_vision_tier: ai_state.staging_vision_tier,
        paused: ai_state.paused,
    });

    Ok((StatusCode::ACCEPTED, Json(ai_state)))
}

/// `POST /api/admin/ai/chat-tier` (RequireAdmin -> `200 OK` `AiIndexStateView`; instant hot-swap).
pub async fn set_chat_tier(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<SetChatTierRequest>,
) -> Result<Json<AiIndexStateView>, AppError> {
    state
        .resources
        .configure(apply_chat_tier(state.clone(), req))
        .await
}

async fn apply_chat_tier(
    state: Arc<AppState>,
    req: SetChatTierRequest,
) -> Result<Json<AiIndexStateView>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let tier = req.tier;
    let vlm_rerank_enabled = req.vlm_rerank_enabled;
    let prev_state = state.db.read(repo::ai::get_ai_index_state).await?;
    if prev_state.active_chat_tier == tier
        && vlm_rerank_enabled.is_none_or(|v| v == prev_state.vlm_rerank_enabled)
    {
        return Ok(Json(prev_state));
    }
    if state.resources.busy() {
        return Err(AppError::conflict(
            "Wait for the current reply to finish or stop it before changing the chat model.",
        ));
    }
    let ai_state = state
        .db
        .write(move |conn| repo::ai::set_chat_tier(conn, tier, vlm_rerank_enabled, now_ms))
        .await?;

    // Evict any previously running llama-server sidecar when switching chat tiers so
    // switching Tier 3 -> Tier 0 (or Tier 2) doesn't strand a 4–15 GB model in memory.
    state.resources.pending_plan.lock().take();
    let host = state.clone();
    tokio::task::spawn_blocking(move || {
        let pipeline = host.ai.pipeline();
        host.resources.evict_chat(pipeline, Duration::ZERO);
        pipeline.chat.clear_cpu_fallback();
    })
    .await
    .map_err(|e| AppError::internal(e.to_string()))?;

    let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
        active_vision_tier: ai_state.active_vision_tier,
        staging_vision_tier: ai_state.staging_vision_tier,
        paused: ai_state.paused,
    });

    Ok(Json(ai_state))
}

/// `POST /api/admin/ai/reindex` (RequireAdmin -> `202 Accepted`).
pub async fn reindex_ai(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<ReindexAiRequest>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let reset_count = if req.scope == ReindexScope::All {
        state.resources.interrupt_analysis();
        let _guard = state.ai.worker_lock.lock().await;
        let count = state
            .db
            .write(move |conn| repo::analysis::request_refresh(conn, now_ms))
            .await?;
        state.ai.reset_retries();
        state.resources.dashboard.lock().await.take();
        count
    } else {
        0
    };

    state.ai.notify_work();

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": req.scope,
            "reset_count": reset_count,
        })),
    ))
}

/// `POST /api/admin/ai/pause` (RequireAdmin -> `200 OK` `AiIndexStateView`).
pub async fn pause_ai(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<AiIndexStateView>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let ai_state = state
        .db
        .write(move |conn| repo::ai::set_ai_paused(conn, true, now_ms))
        .await?;
    state.resources.interrupt_analysis();
    state.resources.dashboard.lock().await.take();

    let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
        active_vision_tier: ai_state.active_vision_tier,
        staging_vision_tier: ai_state.staging_vision_tier,
        paused: ai_state.paused,
    });

    Ok(Json(ai_state))
}

/// `POST /api/admin/ai/resume` (RequireAdmin -> `200 OK` `AiIndexStateView`).
pub async fn resume_ai(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<AiIndexStateView>, AppError> {
    let now_ms = Utc::now().timestamp_millis();
    let ai_state = state
        .db
        .write(move |conn| repo::ai::set_ai_paused(conn, false, now_ms))
        .await?;

    state.ai.notify_work();
    let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
        active_vision_tier: ai_state.active_vision_tier,
        staging_vision_tier: ai_state.staging_vision_tier,
        paused: ai_state.paused,
    });

    Ok(Json(ai_state))
}

/// `PATCH /api/admin/ai/settings` (RequireAdmin -> `200 OK` `AiIndexStateView`).
pub async fn update_ai_settings(
    RequireAdmin(_auth): RequireAdmin,
    State(state): State<Arc<AppState>>,
    ApiJson(req): ApiJson<UpdateAiSettingsRequest>,
) -> Result<Json<AiIndexStateView>, AppError> {
    if let Some(frames) = req.video_max_frames {
        if !(1..=120).contains(&frames) {
            return Err(AppError::validation(
                "video_max_frames must be between 1 and 120.",
            ));
        }
    }

    let now_ms = Utc::now().timestamp_millis();
    let default_paths = state.default_paths.clone();
    // Serialize the quality and the backend change with batches that could
    // otherwise write documents using an earlier quality label.
    let _worker = if req.ocr_quality.is_some() {
        state.resources.interrupt_analysis();
        Some(state.ai.worker_lock.lock().await)
    } else {
        None
    };
    let ocr_models_ready = req.ocr_quality.is_some_and(|quality| {
        pair_ready(
            state.ai.models_dir(),
            [quality.det_model_id(), quality.rec_model_id()],
        )
    });

    let (ai_state, updated_settings, ocr_quality_changed) = state
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            if let Some(secs) = req.idle_unload_secs {
                repo::ai::update_ai_idle_unload_secs(&tx, secs, now_ms)?;
            }
            let mut ocr_quality_changed = false;
            if let Some(quality) = req.ocr_quality {
                let previous = repo::ai::get_ai_index_state(&tx)?.ocr_quality;
                if previous != quality {
                    repo::ai::set_ocr_quality(&tx, quality, now_ms)?;
                    ocr_quality_changed = true;
                    if ocr_models_ready {
                        repo::analysis::requeue_missing(
                            &tx,
                            OptionalEngine::Text(quality),
                            now_ms,
                        )?;
                    }
                }
            }
            let updated_settings = if let Some(frames) = req.video_max_frames {
                let mut settings = repo::settings::load_app_settings(&tx, &default_paths)?;
                settings.video_max_frames = frames;
                repo::settings::save_app_settings(&tx, &settings)?;
                Some(settings)
            } else {
                None
            };
            let st = repo::ai::get_ai_index_state(&tx)?;
            tx.commit()?;
            Ok((st, updated_settings, ocr_quality_changed))
        })
        .await?;

    if let Some(settings) = updated_settings {
        let _ = state.ws_tx.send(WsServerEvent::SettingsChanged {
            settings,
            mdns: None,
        });
    }
    if ocr_quality_changed {
        state.ai.pipeline().ocr.set_quality(ai_state.ocr_quality);
        state.resources.dashboard.lock().await.take();
        state.ai.notify_work();
        let _ = state.ws_tx.send(WsServerEvent::AiStateChanged {
            active_vision_tier: ai_state.active_vision_tier,
            staging_vision_tier: ai_state.staging_vision_tier,
            paused: ai_state.paused,
        });
    }

    Ok(Json(ai_state))
}

/// A detailed count on demand only, separate from frequent chat/heartbeat updates.
pub async fn analysis_progress(
    RequireAdmin(_): RequireAdmin,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, AppError> {
    let mut counts = state
        .db
        .read(|db| {
            let st = repo::ai::get_ai_index_state(db)?;
            repo::analysis::progress(db, st.active_vision_tier, st.ocr_quality)
        })
        .await?;
    counts["retrying"] = json!(state.ai.decode_backoff_len());
    Ok(Json(counts))
}

#[cfg(test)]
mod installation_tests {
    use super::*;
    use truongphoto_core::OcrQuality::{Better, Standard};

    #[test]
    fn only_a_complete_selected_pair_enables_analysis() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let install = |id: &str| {
            let spec = find_model_spec(id).unwrap();
            for file in spec.files {
                let path = model_dir(root, id).join(file.filename);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"fixture").unwrap();
            }
            spec
        };
        let detector = install("yunet");
        assert!(installed_engine(root, detector, Standard).is_none());
        let embedder = install("auraface-v1");
        assert!(matches!(
            installed_engine(root, embedder, Standard),
            Some(OptionalEngine::Faces)
        ));
        let text = install(Better.det_model_id());
        assert!(installed_engine(root, text, Better).is_none());
        let recognition = install(Better.rec_model_id());
        assert!(installed_engine(root, recognition, Standard).is_none());
        assert!(matches!(
            installed_engine(root, recognition, Better),
            Some(OptionalEngine::Text(Better))
        ));
    }
}
