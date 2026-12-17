//! Background preview worker.
//!
//! Periodically scans physical files that have no preview yet and generates
//! one: raster thumbnails for images, videos and PDFs, or a text excerpt for
//! plain text and Word/Excel documents. Previews are stored in `file_previews`
//! and served read-only; the original blob is never modified.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::db::repos::{PreviewRepository, StorageObjectRepository};
use crate::models::{PreviewKind, PreviewStatus};
use crate::utils::preview::{classify, generate, GenerateError, PreviewInput};
use crate::AppState;

const WORKER_NAME: &str = "preview";
/// Cap on the in-memory blob size handed to preview generation when the
/// backend has no local path (FTP with local staging disabled).
const MAX_MEMORY_INPUT_BYTES: usize = 512 * 1024 * 1024;

pub async fn run_preview_worker(
    state: Arc<AppState>,
    interval: Duration,
    mut shutdown: broadcast::Receiver<()>,
) {
    let interval = interval.max(Duration::from_millis(250));
    info!("preview worker started with interval {:?}", interval);
    log_tool_availability().await;

    loop {
        let generated = match run_preview_cycle(&state).await {
            Ok(count) => count,
            Err(e) => {
                warn!("{}: preview cycle failed: {}", WORKER_NAME, e);
                0
            }
        };
        if generated > 0 {
            debug!("{}: processed {} file(s)", WORKER_NAME, generated);
        }

        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.recv() => {
                info!("preview worker shutting down");
                break;
            }
        }
    }
}

/// One pass over the backlog. Returns how many files were processed.
pub async fn run_preview_cycle(state: &AppState) -> Result<usize, String> {
    let limit = state.config.worker.batch_size.max(1) as i64;
    let candidates = PreviewRepository::list_candidates(state.db.pool(), limit)
        .await
        .map_err(|e| e.to_string())?;

    let mut processed = 0usize;
    for candidate in candidates {
        if let Err(e) = process_candidate(state, &candidate).await {
            warn!(
                "{}: failed to process '{}': {}",
                WORKER_NAME, candidate.original_name, e
            );
        }
        processed += 1;
    }
    Ok(processed)
}

async fn process_candidate(
    state: &AppState,
    candidate: &crate::db::repos::PreviewCandidate,
) -> Result<(), String> {
    let Some(file_id) = candidate.file_uuid() else {
        return Err("invalid file id".to_string());
    };

    let Some(target) = classify(candidate.mime_type.as_deref(), &candidate.original_name) else {
        PreviewRepository::save_status(
            state.db.pool(),
            file_id,
            // Kind is a placeholder for unsupported files; they carry no
            // content and the API reports `unsupported`.
            PreviewKind::Thumbnail,
            PreviewStatus::Unsupported,
            Some("no preview available for this file type"),
        )
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    };
    let kind = target.kind();

    let objects = StorageObjectRepository::find_by_file_id(state.db.pool(), file_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some((object, backend)) = ({
        let storage = state.storage.read().await;
        objects.iter().find_map(|obj| {
            storage
                .get(&obj.backend)
                .map(|backend| (obj.clone(), backend))
        })
    }) else {
        PreviewRepository::save_status(
            state.db.pool(),
            file_id,
            kind,
            PreviewStatus::Failed,
            Some("no registered storage backend holds this file"),
        )
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    };

    // Prefer a path on local disk so ffmpeg/pdftoppm stream directly from the
    // file instead of buffering the whole blob in memory.
    let local_path = backend
        .local_path(&object.storage_path)
        .filter(|path| path.is_file());

    let result = match local_path {
        Some(path) => {
            generate(
                &PreviewInput::Path(&path),
                target,
                &candidate.original_name,
            )
            .await
        }
        None => {
            let data = match backend.get(&object.storage_path).await {
                Ok(Some(data)) => data,
                Ok(None) => {
                    PreviewRepository::save_status(
                        state.db.pool(),
                        file_id,
                        kind,
                        PreviewStatus::Failed,
                        Some("file data not found in storage"),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    return Ok(());
                }
                Err(e) => {
                    let reason = format!("failed to read file from storage: {e}");
                    PreviewRepository::save_status(
                        state.db.pool(),
                        file_id,
                        kind,
                        PreviewStatus::Failed,
                        Some(&reason),
                    )
                    .await
                    .map_err(|e2| e2.to_string())?;
                    return Ok(());
                }
            };
            if data.len() > MAX_MEMORY_INPUT_BYTES {
                PreviewRepository::save_status(
                    state.db.pool(),
                    file_id,
                    kind,
                    PreviewStatus::Unsupported,
                    Some("file is too large to preview without a local copy"),
                )
                .await
                .map_err(|e| e.to_string())?;
                return Ok(());
            }
            generate(
                &PreviewInput::Bytes(&data),
                target,
                &candidate.original_name,
            )
            .await
        }
    };

    match result {
        Ok(preview) => {
            PreviewRepository::save_ready(
                state.db.pool(),
                file_id,
                preview.kind,
                &preview.mime_type,
                &preview.content,
            )
            .await
            .map_err(|e| e.to_string())?;
        }
        Err(GenerateError::Unsupported(reason)) => {
            debug!(
                "{}: unsupported preview for '{}': {}",
                WORKER_NAME, candidate.original_name, reason
            );
            PreviewRepository::save_status(
                state.db.pool(),
                file_id,
                kind,
                PreviewStatus::Unsupported,
                Some(&reason),
            )
            .await
            .map_err(|e| e.to_string())?;
        }
        Err(GenerateError::Failed(reason)) => {
            debug!(
                "{}: preview failed for '{}': {}",
                WORKER_NAME, candidate.original_name, reason
            );
            PreviewRepository::save_status(
                state.db.pool(),
                file_id,
                kind,
                PreviewStatus::Failed,
                Some(&reason),
            )
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

async fn log_tool_availability() {
    for tool in ["ffmpeg", "pdftoppm"] {
        let found = tokio::process::Command::new(tool)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok();
        if found {
            info!("preview worker: '{tool}' available");
        } else {
            warn!(
                "preview worker: '{tool}' not found; matching file types will fail to thumbnail"
            );
        }
    }
}
