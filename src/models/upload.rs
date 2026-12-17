use chrono::{DateTime, Utc};
use uuid::Uuid;

pub const UPLOAD_STATUS_ACTIVE: &str = "active";
pub const UPLOAD_STATUS_COMPLETING: &str = "completing";
pub const UPLOAD_STATUS_COMPLETED: &str = "completed";

/// A resumable chunked-upload session.
#[derive(Debug, Clone)]
pub struct UploadSession {
    pub id: Uuid,
    pub user_id: Uuid,
    pub original_name: String,
    pub mime_type: Option<String>,
    pub bucket_name: Option<String>,
    pub folder_id: Option<Uuid>,
    pub conflict_mode: String,
    pub total_size: i64,
    pub chunk_size: u64,
    pub total_chunks: u32,
    pub status: String,
    pub completed_user_file_id: Option<Uuid>,
    pub completed_duplicate: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl UploadSession {
    /// Create a fresh `active` session. The staging directory is created by the
    /// controller after the row is persisted.
    #[allow(clippy::too_many_arguments)]
    pub fn new_active(
        user_id: Uuid,
        original_name: String,
        mime_type: Option<String>,
        bucket_name: Option<String>,
        folder_id: Option<Uuid>,
        conflict_mode: impl Into<String>,
        total_size: i64,
        chunk_size: u64,
        total_chunks: u32,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            user_id,
            original_name,
            mime_type,
            bucket_name,
            folder_id,
            conflict_mode: conflict_mode.into(),
            total_size,
            chunk_size,
            total_chunks,
            status: UPLOAD_STATUS_ACTIVE.to_string(),
            completed_user_file_id: None,
            completed_duplicate: false,
            created_at: now,
            updated_at: now,
            expires_at,
        }
    }

    pub fn is_active(&self) -> bool {
        self.status == UPLOAD_STATUS_ACTIVE
    }

    pub fn is_completing(&self) -> bool {
        self.status == UPLOAD_STATUS_COMPLETING
    }

    pub fn is_completed(&self) -> bool {
        self.status == UPLOAD_STATUS_COMPLETED
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }

    /// Byte range expected for chunk `index`, or `None` when out of range.
    pub fn chunk_len(&self, index: u32) -> Option<u64> {
        if index >= self.total_chunks {
            return None;
        }
        let total = u64::try_from(self.total_size).ok()?;
        let start = (index as u64).saturating_mul(self.chunk_size);
        if start >= total {
            return None;
        }
        Some(self.chunk_size.min(total - start))
    }
}

/// Metadata for one received chunk of an upload session.
#[derive(Debug, Clone)]
pub struct UploadChunk {
    pub chunk_index: u32,
    pub size: i64,
    pub blake3_hash: String,
    pub created_at: DateTime<Utc>,
}

/// Effective upload limits. Values come from admin settings in the database,
/// falling back to the deployment config defaults when no admin value is set.
#[derive(Debug, Clone, Copy)]
pub struct UploadLimits {
    pub max_upload_size_mb: u64,
    pub upload_chunk_size_mb: u64,
}

impl UploadLimits {
    pub fn max_upload_size_bytes(&self) -> u64 {
        self.max_upload_size_mb.saturating_mul(1024 * 1024)
    }

    pub fn upload_chunk_size_bytes(&self) -> u64 {
        self.upload_chunk_size_mb
            .max(1)
            .saturating_mul(1024 * 1024)
    }
}
