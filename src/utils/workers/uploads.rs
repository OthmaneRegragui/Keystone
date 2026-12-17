//! Background cleanup of expired chunked-upload sessions.
//!
//! Sessions that see no progress for the inactivity window are deleted from
//! the database (cascading their chunk rows) and their staged chunks are
//! removed from disk so abandoned uploads cannot fill the storage volume.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::db::repos::UploadSessionRepository;
use crate::AppState;

const WORKER_NAME: &str = "upload-cleanup";

pub async fn run_upload_cleanup_worker(
    state: Arc<AppState>,
    interval: Duration,
    mut shutdown: broadcast::Receiver<()>,
) {
    let interval = interval.max(Duration::from_secs(1));
    info!("{} worker started with interval {:?}", WORKER_NAME, interval);

    loop {
        if let Err(e) = cleanup_expired_uploads(&state).await {
            warn!("{}: cleanup cycle failed: {}", WORKER_NAME, e);
        }

        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.recv() => {
                info!("{} worker shutting down", WORKER_NAME);
                break;
            }
        }
    }
}

/// Delete expired upload sessions and their staging directories. Returns how
/// many session rows were removed.
pub async fn cleanup_expired_uploads(state: &AppState) -> Result<usize, String> {
    let ids = UploadSessionRepository::delete_expired(state.db.pool(), Utc::now())
        .await
        .map_err(|e| e.to_string())?;
    let root = state.config.storage.upload_staging_root();
    for id in &ids {
        let dir = root.join(id.to_string());
        if tokio::fs::metadata(&dir).await.is_ok() {
            if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(
                        "{}: failed to remove staging dir for {}: {}",
                        WORKER_NAME, id, e
                    );
                }
            }
        }
    }
    if !ids.is_empty() {
        debug!("{}: removed {} expired session(s)", WORKER_NAME, ids.len());
    }
    Ok(ids.len())
}
