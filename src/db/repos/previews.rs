use chrono::Utc;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::models::{FilePreview, PreviewKind, PreviewStatus};

#[derive(Debug, Clone, FromRow)]
struct FilePreviewRow {
    pub id: String,
    pub file_id: String,
    pub kind: String,
    pub status: String,
    pub mime_type: Option<String>,
    pub content: Option<Vec<u8>>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl FilePreviewRow {
    fn into_model(self) -> AppResult<FilePreview> {
        let kind = PreviewKind::parse(&self.kind)
            .ok_or_else(|| AppError::Internal(format!("invalid preview kind '{}'", self.kind)))?;
        let status = PreviewStatus::parse(&self.status).ok_or_else(|| {
            AppError::Internal(format!("invalid preview status '{}'", self.status))
        })?;
        let id = Uuid::parse_str(&self.id)
            .map_err(|e| AppError::Internal(format!("invalid preview id: {e}")))?;
        let file_id = Uuid::parse_str(&self.file_id)
            .map_err(|e| AppError::Internal(format!("invalid preview file_id: {e}")))?;
        let created_at = chrono::DateTime::parse_from_rfc3339(&self.created_at)
            .map_err(|e| AppError::Internal(format!("invalid preview created_at: {e}")))?
            .with_timezone(&Utc);
        let updated_at = chrono::DateTime::parse_from_rfc3339(&self.updated_at)
            .map_err(|e| AppError::Internal(format!("invalid preview updated_at: {e}")))?
            .with_timezone(&Utc);
        Ok(FilePreview {
            id,
            file_id,
            kind,
            status,
            mime_type: self.mime_type,
            content: self.content,
            error: self.error,
            created_at,
            updated_at,
        })
    }
}

/// A physical file that has no preview row yet.
#[derive(Debug, Clone, FromRow)]
pub struct PreviewCandidate {
    pub file_id: String,
    pub original_name: String,
    pub mime_type: Option<String>,
}

impl PreviewCandidate {
    pub fn file_uuid(&self) -> Option<Uuid> {
        Uuid::parse_str(&self.file_id).ok()
    }
}

pub struct PreviewRepository;

impl PreviewRepository {
    /// Insert a `pending` row for a file. No-op when a row already exists.
    pub async fn create_pending(
        pool: &PgPool,
        file_id: Uuid,
        kind: PreviewKind,
    ) -> AppResult<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO file_previews (id, file_id, kind, status, created_at, updated_at)
               VALUES ($1, $2, $3, 'pending', $4, $4)
               ON CONFLICT (file_id) DO NOTHING"#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(file_id.to_string())
        .bind(kind.as_str())
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create preview row: {e}")))?;
        Ok(())
    }

    pub async fn find_by_file_id(
        pool: &PgPool,
        file_id: Uuid,
    ) -> AppResult<Option<FilePreview>> {
        let row = sqlx::query_as::<_, FilePreviewRow>(
            "SELECT * FROM file_previews WHERE file_id = $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(file_id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query preview: {e}")))?;

        row.map(FilePreviewRow::into_model).transpose()
    }

    /// Store a finished preview, replacing any existing row for the file.
    pub async fn save_ready(
        pool: &PgPool,
        file_id: Uuid,
        kind: PreviewKind,
        mime_type: &str,
        content: &[u8],
    ) -> AppResult<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO file_previews
                   (id, file_id, kind, status, mime_type, content, error, created_at, updated_at)
               VALUES ($1, $2, $3, 'ready', $4, $5, NULL, $6, $6)
               ON CONFLICT (file_id) DO UPDATE SET
                   kind = EXCLUDED.kind,
                   status = 'ready',
                   mime_type = EXCLUDED.mime_type,
                   content = EXCLUDED.content,
                   error = NULL,
                   updated_at = EXCLUDED.updated_at"#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(file_id.to_string())
        .bind(kind.as_str())
        .bind(mime_type)
        .bind(content)
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to store preview: {e}")))?;
        Ok(())
    }

    /// Record a terminal non-ready state (`unsupported` or `failed`).
    pub async fn save_status(
        pool: &PgPool,
        file_id: Uuid,
        kind: PreviewKind,
        status: PreviewStatus,
        error: Option<&str>,
    ) -> AppResult<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO file_previews
                   (id, file_id, kind, status, mime_type, content, error, created_at, updated_at)
               VALUES ($1, $2, $3, $4, NULL, NULL, $5, $6, $6)
               ON CONFLICT (file_id) DO UPDATE SET
                   kind = EXCLUDED.kind,
                   status = EXCLUDED.status,
                   mime_type = NULL,
                   content = NULL,
                   error = EXCLUDED.error,
                   updated_at = EXCLUDED.updated_at"#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(file_id.to_string())
        .bind(kind.as_str())
        .bind(status.as_str())
        .bind(error)
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to update preview status: {e}")))?;
        Ok(())
    }

    /// Physical files that still need a preview generated (live `user_files`
    /// rows only). Oldest first so a large existing library backfills in
    /// upload order.
    pub async fn list_candidates(
        pool: &PgPool,
        limit: i64,
    ) -> AppResult<Vec<PreviewCandidate>> {
        let rows = sqlx::query_as::<_, PreviewCandidate>(
            r#"SELECT f.id AS file_id,
                      f.original_name,
                      COALESCE(
                          f.mime_type,
                          (SELECT uf.mime_type FROM user_files uf
                           WHERE uf.file_id = f.id AND uf.mime_type IS NOT NULL
                           ORDER BY uf.created_at ASC
                           LIMIT 1)
                      ) AS mime_type
               FROM files f
               WHERE (
                     NOT EXISTS (SELECT 1 FROM file_previews p WHERE p.file_id = f.id)
                     OR EXISTS (
                         SELECT 1 FROM file_previews p
                         WHERE p.file_id = f.id AND p.status = 'pending'
                     )
                 )
                 AND EXISTS (
                     SELECT 1 FROM user_files uf
                     WHERE uf.file_id = f.id AND uf.purged_at IS NULL
                 )
               ORDER BY f.created_at ASC
               LIMIT $1"#,
        )
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list preview candidates: {e}")))?;
        Ok(rows)
    }

    /// All file ids currently registered in the preview table (used by tests
    /// and diagnostics; cheap thanks to the file_id index).
    pub async fn count_by_status(pool: &PgPool, status: PreviewStatus) -> AppResult<i64> {
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM file_previews WHERE status = $1")
                .bind(status.as_str())
                .fetch_one(pool)
                .await
                .map_err(|e| AppError::Internal(format!("failed to count previews: {e}")))?;
        Ok(count)
    }
}
