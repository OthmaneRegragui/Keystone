use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::models::{UploadChunk, UploadSession};

#[derive(Debug, Clone, FromRow)]
struct UploadSessionRow {
    id: String,
    user_id: String,
    original_name: String,
    mime_type: Option<String>,
    bucket_name: Option<String>,
    folder_id: Option<String>,
    conflict_mode: String,
    total_size: i64,
    chunk_size: i64,
    total_chunks: i32,
    status: String,
    completed_user_file_id: Option<String>,
    completed_duplicate: bool,
    created_at: String,
    updated_at: String,
    expires_at: String,
}

fn parse_ts(value: &str, field: &str) -> AppResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| AppError::Internal(format!("invalid upload session {field}: {e}")))
}

fn parse_uuid(value: &str, field: &str) -> AppResult<Uuid> {
    Uuid::parse_str(value)
        .map_err(|e| AppError::Internal(format!("invalid upload session {field}: {e}")))
}

impl UploadSessionRow {
    fn into_model(self) -> AppResult<UploadSession> {
        Ok(UploadSession {
            id: parse_uuid(&self.id, "id")?,
            user_id: parse_uuid(&self.user_id, "user_id")?,
            original_name: self.original_name,
            mime_type: self.mime_type,
            bucket_name: self.bucket_name,
            folder_id: self
                .folder_id
                .as_deref()
                .map(|v| parse_uuid(v, "folder_id"))
                .transpose()?,
            conflict_mode: self.conflict_mode,
            total_size: self.total_size,
            chunk_size: u64::try_from(self.chunk_size)
                .map_err(|_| AppError::Internal("negative upload chunk_size".into()))?,
            total_chunks: u32::try_from(self.total_chunks)
                .map_err(|_| AppError::Internal("negative upload total_chunks".into()))?,
            status: self.status,
            completed_user_file_id: self
                .completed_user_file_id
                .as_deref()
                .map(|v| parse_uuid(v, "completed_user_file_id"))
                .transpose()?,
            completed_duplicate: self.completed_duplicate,
            created_at: parse_ts(&self.created_at, "created_at")?,
            updated_at: parse_ts(&self.updated_at, "updated_at")?,
            expires_at: parse_ts(&self.expires_at, "expires_at")?,
        })
    }
}

#[derive(Debug, Clone, FromRow)]
struct UploadChunkRow {
    chunk_index: i32,
    size: i64,
    blake3_hash: String,
    created_at: String,
}

pub struct UploadSessionRepository;

impl UploadSessionRepository {
    pub async fn create(pool: &PgPool, session: &UploadSession) -> AppResult<()> {
        sqlx::query(
            r#"INSERT INTO upload_sessions
                   (id, user_id, original_name, mime_type, bucket_name, folder_id,
                    conflict_mode, total_size, chunk_size, total_chunks, status,
                    completed_user_file_id, completed_duplicate,
                    created_at, updated_at, expires_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)"#,
        )
        .bind(session.id.to_string())
        .bind(session.user_id.to_string())
        .bind(&session.original_name)
        .bind(session.mime_type.as_deref())
        .bind(session.bucket_name.as_deref())
        .bind(session.folder_id.map(|id| id.to_string()))
        .bind(&session.conflict_mode)
        .bind(session.total_size)
        .bind(session.chunk_size as i64)
        .bind(session.total_chunks as i32)
        .bind(&session.status)
        .bind(session.completed_user_file_id.map(|id| id.to_string()))
        .bind(session.completed_duplicate)
        .bind(session.created_at.to_rfc3339())
        .bind(session.updated_at.to_rfc3339())
        .bind(session.expires_at.to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create upload session: {e}")))?;
        Ok(())
    }

    pub async fn find_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<UploadSession>> {
        let row = sqlx::query_as::<_, UploadSessionRow>(
            "SELECT * FROM upload_sessions WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query upload session: {e}")))?;
        row.map(UploadSessionRow::into_model).transpose()
    }

    pub async fn find_by_id_for_user(
        pool: &PgPool,
        id: Uuid,
        user_id: Uuid,
    ) -> AppResult<Option<UploadSession>> {
        let row = sqlx::query_as::<_, UploadSessionRow>(
            "SELECT * FROM upload_sessions WHERE id = $1 AND user_id = $2",
        )
        .bind(id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query upload session: {e}")))?;
        row.map(UploadSessionRow::into_model).transpose()
    }

    pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
        let affected = sqlx::query("DELETE FROM upload_sessions WHERE id = $1")
            .bind(id.to_string())
            .execute(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to delete upload session: {e}")))?
            .rows_affected();
        Ok(affected > 0)
    }

    /// Sliding expiry refresh after progress is made. Only active sessions move.
    pub async fn touch(
        pool: &PgPool,
        id: Uuid,
        updated_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> AppResult<bool> {
        let affected = sqlx::query(
            "UPDATE upload_sessions SET updated_at = $1, expires_at = $2 \
             WHERE id = $3 AND status = 'active'",
        )
        .bind(updated_at.to_rfc3339())
        .bind(expires_at.to_rfc3339())
        .bind(id.to_string())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to refresh upload session: {e}")))?
        .rows_affected();
        Ok(affected > 0)
    }

    /// Atomically move a session between states. Returns whether this caller
    /// won the transition, which serializes concurrent complete requests.
    pub async fn transition_status(
        pool: &PgPool,
        id: Uuid,
        from: &str,
        to: &str,
        updated_at: DateTime<Utc>,
    ) -> AppResult<bool> {
        let affected = sqlx::query(
            "UPDATE upload_sessions SET status = $1, updated_at = $2 \
             WHERE id = $3 AND status = $4",
        )
        .bind(to)
        .bind(updated_at.to_rfc3339())
        .bind(id.to_string())
        .bind(from)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to update upload session status: {e}")))?
        .rows_affected();
        Ok(affected > 0)
    }

    pub async fn mark_completed(
        pool: &PgPool,
        id: Uuid,
        user_file_id: Uuid,
        duplicate: bool,
        updated_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> AppResult<()> {
        sqlx::query(
            "UPDATE upload_sessions \
             SET status = 'completed', completed_user_file_id = $1, completed_duplicate = $2, \
                 updated_at = $3, expires_at = $4 \
             WHERE id = $5",
        )
        .bind(user_file_id.to_string())
        .bind(duplicate)
        .bind(updated_at.to_rfc3339())
        .bind(expires_at.to_rfc3339())
        .bind(id.to_string())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to complete upload session: {e}")))?;
        Ok(())
    }

    pub async fn upsert_chunk(
        pool: &PgPool,
        session_id: Uuid,
        chunk_index: u32,
        size: i64,
        blake3_hash: &str,
        created_at: DateTime<Utc>,
    ) -> AppResult<()> {
        sqlx::query(
            r#"INSERT INTO upload_chunks (session_id, chunk_index, size, blake3_hash, created_at)
               VALUES ($1, $2, $3, $4, $5)
               ON CONFLICT (session_id, chunk_index) DO UPDATE SET
                   size = EXCLUDED.size,
                   blake3_hash = EXCLUDED.blake3_hash,
                   created_at = EXCLUDED.created_at"#,
        )
        .bind(session_id.to_string())
        .bind(chunk_index as i32)
        .bind(size)
        .bind(blake3_hash)
        .bind(created_at.to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to record upload chunk: {e}")))?;
        Ok(())
    }

    pub async fn delete_chunk(
        pool: &PgPool,
        session_id: Uuid,
        chunk_index: u32,
    ) -> AppResult<()> {
        sqlx::query(
            "DELETE FROM upload_chunks WHERE session_id = $1 AND chunk_index = $2",
        )
        .bind(session_id.to_string())
        .bind(chunk_index as i32)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to delete upload chunk row: {e}")))?;
        Ok(())
    }

    pub async fn list_chunks(
        pool: &PgPool,
        session_id: Uuid,
    ) -> AppResult<Vec<UploadChunk>> {
        let rows = sqlx::query_as::<_, UploadChunkRow>(
            "SELECT chunk_index, size, blake3_hash, created_at FROM upload_chunks \
             WHERE session_id = $1 ORDER BY chunk_index ASC",
        )
        .bind(session_id.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list upload chunks: {e}")))?;

        rows.into_iter()
            .map(|row| {
                Ok(UploadChunk {
                    chunk_index: u32::try_from(row.chunk_index).map_err(|_| {
                        AppError::Internal("negative upload chunk index".into())
                    })?,
                    size: row.size,
                    blake3_hash: row.blake3_hash,
                    created_at: parse_ts(&row.created_at, "chunk created_at")?,
                })
            })
            .collect()
    }

    /// Delete every session whose expiry has passed (active, completing or old
    /// completed rows) and return their ids so the caller can remove staging
    /// directories.
    pub async fn delete_expired(pool: &PgPool, now: DateTime<Utc>) -> AppResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "DELETE FROM upload_sessions WHERE expires_at <= $1 RETURNING id",
        )
        .bind(now.to_rfc3339())
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to expire upload sessions: {e}")))?;

        ids.into_iter()
            .map(|id| parse_uuid(&id, "id"))
            .collect()
    }
}
