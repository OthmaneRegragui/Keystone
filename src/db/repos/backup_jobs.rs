use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::rows::BackupJobRow;
use crate::error::{AppError, AppResult};
use crate::models::BackupJob;

pub struct NewBackupJob {
    pub id: Uuid,
    pub name: String,
    pub source_bucket: String,
    pub target_bucket: String,
    pub target_path: String,
    pub owner_user_id: Uuid,
    pub include_index: bool,
    pub include_zip: bool,
    pub skip_unchanged: bool,
    pub schedule_freq: String,
    pub schedule_day: Option<i32>,
    pub schedule_time: String,
    pub enabled: bool,
    pub next_run_at: Option<String>,
}

pub struct BackupJobChanges {
    pub name: String,
    pub source_bucket: String,
    pub target_bucket: String,
    pub target_path: String,
    pub owner_user_id: Uuid,
    pub include_index: bool,
    pub include_zip: bool,
    pub skip_unchanged: bool,
    pub schedule_freq: String,
    pub schedule_day: Option<i32>,
    pub schedule_time: String,
    pub enabled: bool,
    pub next_run_at: Option<String>,
}

/// The result of one backup run. `index_*`/`zip_*` are the metadata that is
/// currently valid for each artifact: the worker copies the previous values
/// through when a run is skipped so nothing is lost.
pub struct BackupCompletion<'a> {
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub files_count: i32,
    pub source_bytes: i64,
    pub signature: Option<&'a str>,
    pub index_path: Option<&'a str>,
    pub index_size: Option<i64>,
    pub index_hash: Option<&'a str>,
    pub zip_path: Option<&'a str>,
    pub zip_size: Option<i64>,
    pub zip_hash: Option<&'a str>,
    pub next_run_at: Option<&'a str>,
}

pub struct BackupJobRepository;

/// Joined select used by the admin-facing reads so the DTO can show the owner
/// username without a second round trip.
const SELECT_JOB: &str = "SELECT b.*, u.username AS owner_username \
     FROM backup_jobs b LEFT JOIN users u ON u.id = b.owner_user_id";

impl BackupJobRepository {
    pub async fn create(pool: &PgPool, job: NewBackupJob) -> AppResult<BackupJob> {
        let now = Utc::now().to_rfc3339();
        let id = job.id;
        sqlx::query(
            r#"INSERT INTO backup_jobs
                   (id, name, source_bucket, target_bucket, target_path,
                    owner_user_id, include_index, include_zip, skip_unchanged,
                    schedule_freq, schedule_day, schedule_time, enabled,
                    next_run_at, created_at, updated_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $15)"#,
        )
        .bind(id.to_string())
        .bind(job.name)
        .bind(job.source_bucket)
        .bind(job.target_bucket)
        .bind(job.target_path)
        .bind(job.owner_user_id.to_string())
        .bind(job.include_index)
        .bind(job.include_zip)
        .bind(job.skip_unchanged)
        .bind(job.schedule_freq)
        .bind(job.schedule_day)
        .bind(job.schedule_time)
        .bind(job.enabled)
        .bind(job.next_run_at)
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create backup job: {e}")))?;

        Self::find_by_id(pool, id)
            .await?
            .ok_or_else(|| AppError::Internal("backup job not found after insert".into()))
    }

    pub async fn list(pool: &PgPool) -> AppResult<Vec<BackupJob>> {
        let rows = sqlx::query_as::<_, BackupJobRow>(&format!(
            "{SELECT_JOB} ORDER BY b.created_at ASC"
        ))
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list backup jobs: {e}")))?;

        Ok(rows.into_iter().map(BackupJob::from).collect())
    }

    pub async fn find_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<BackupJob>> {
        let row = sqlx::query_as::<_, BackupJobRow>(&format!("{SELECT_JOB} WHERE b.id = $1"))
            .bind(id.to_string())
            .fetch_optional(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to find backup job: {e}")))?;

        Ok(row.map(BackupJob::from))
    }

    pub async fn update(
        pool: &PgPool,
        id: Uuid,
        changes: BackupJobChanges,
    ) -> AppResult<Option<BackupJob>> {
        let now = Utc::now().to_rfc3339();
        let affected = sqlx::query(
            r#"UPDATE backup_jobs
               SET name = $2, source_bucket = $3, target_bucket = $4,
                   target_path = $5, owner_user_id = $6, include_index = $7,
                   include_zip = $8, skip_unchanged = $9,
                   schedule_freq = $10, schedule_day = $11,
                   schedule_time = $12, enabled = $13, next_run_at = $14,
                   updated_at = $15
               WHERE id = $1"#,
        )
        .bind(id.to_string())
        .bind(changes.name)
        .bind(changes.source_bucket)
        .bind(changes.target_bucket)
        .bind(changes.target_path)
        .bind(changes.owner_user_id.to_string())
        .bind(changes.include_index)
        .bind(changes.include_zip)
        .bind(changes.skip_unchanged)
        .bind(changes.schedule_freq)
        .bind(changes.schedule_day)
        .bind(changes.schedule_time)
        .bind(changes.enabled)
        .bind(changes.next_run_at)
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to update backup job: {e}")))?
        .rows_affected();

        if affected == 0 {
            return Ok(None);
        }
        Self::find_by_id(pool, id).await
    }

    pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
        let affected = sqlx::query("DELETE FROM backup_jobs WHERE id = $1")
            .bind(id.to_string())
            .execute(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to delete backup job: {e}")))?
            .rows_affected();
        Ok(affected > 0)
    }

    /// Jobs whose scheduled time has arrived and that are not already running.
    /// Disabled jobs are normally skipped because their `next_run_at` is NULL;
    /// "Run now" re-arms a disabled job by setting `next_run_at` to now.
    pub async fn list_due(pool: &PgPool, now: &str) -> AppResult<Vec<BackupJob>> {
        let rows = sqlx::query_as::<_, BackupJobRow>(
            r#"SELECT * FROM backup_jobs
               WHERE next_run_at IS NOT NULL AND next_run_at <= $1 AND NOT running
               ORDER BY next_run_at ASC"#,
        )
        .bind(now)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list due backup jobs: {e}")))?;

        Ok(rows.into_iter().map(BackupJob::from).collect())
    }

    /// Atomically claim a due job so two scheduler ticks cannot run it twice.
    pub async fn claim(pool: &PgPool, id: Uuid, now: &str) -> AppResult<Option<BackupJob>> {
        let row = sqlx::query_as::<_, BackupJobRow>(
            r#"UPDATE backup_jobs
               SET running = TRUE, running_since = $2, last_run_at = $2, updated_at = $2
               WHERE id = $1 AND NOT running
               RETURNING *"#,
        )
        .bind(id.to_string())
        .bind(now)
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to claim backup job: {e}")))?;

        Ok(row.map(BackupJob::from))
    }

    pub async fn finish(
        pool: &PgPool,
        id: Uuid,
        completion: BackupCompletion<'_>,
    ) -> AppResult<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"UPDATE backup_jobs
               SET running = FALSE, running_since = NULL, last_finished_at = $2,
                   last_status = $3, last_error = $4, last_files_count = $5,
                   last_source_bytes = $6, last_signature = $7, index_path = $8,
                   index_size = $9, index_hash = $10, zip_path = $11,
                   zip_size = $12, zip_hash = $13, next_run_at = $14,
                   updated_at = $2
               WHERE id = $1"#,
        )
        .bind(id.to_string())
        .bind(&now)
        .bind(completion.status)
        .bind(completion.error)
        .bind(completion.files_count)
        .bind(completion.source_bytes)
        .bind(completion.signature)
        .bind(completion.index_path)
        .bind(completion.index_size)
        .bind(completion.index_hash)
        .bind(completion.zip_path)
        .bind(completion.zip_size)
        .bind(completion.zip_hash)
        .bind(completion.next_run_at)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to finish backup job: {e}")))?;

        Ok(())
    }

    /// Clear the running marker for jobs interrupted by a process restart.
    pub async fn reset_running(pool: &PgPool) -> AppResult<u64> {
        let affected = sqlx::query(
            "UPDATE backup_jobs SET running = FALSE, running_since = NULL WHERE running = TRUE",
        )
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to reset running backup jobs: {e}")))?
        .rows_affected();
        Ok(affected)
    }

    /// Clear the running marker for jobs that have been stuck since before
    /// `cutoff` (e.g. the process was killed hard and the startup reset was
    /// missed).
    pub async fn reset_stale_running(pool: &PgPool, cutoff: &str) -> AppResult<u64> {
        let affected = sqlx::query(
            r#"UPDATE backup_jobs
               SET running = FALSE, running_since = NULL
               WHERE running AND running_since IS NOT NULL AND running_since < $1"#,
        )
        .bind(cutoff)
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to reset stale backup jobs: {e}")))?
        .rows_affected();
        Ok(affected)
    }

    pub async fn set_next_run_at(
        pool: &PgPool,
        id: Uuid,
        next_run_at: Option<&str>,
    ) -> AppResult<()> {
        sqlx::query("UPDATE backup_jobs SET next_run_at = $2, updated_at = $3 WHERE id = $1")
            .bind(id.to_string())
            .bind(next_run_at)
            .bind(Utc::now().to_rfc3339())
            .execute(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to schedule backup job: {e}")))?;
        Ok(())
    }

    /// Enabled jobs that have never been scheduled (e.g. created before the
    /// scheduler existed). Returns `(id, schedule_freq, schedule_day, schedule_time)`.
    pub async fn list_enabled_without_next_run(
        pool: &PgPool,
    ) -> AppResult<Vec<(String, String, Option<i32>, String)>> {
        let rows = sqlx::query_as::<_, (String, String, Option<i32>, String)>(
            "SELECT id, schedule_freq, schedule_day, schedule_time FROM backup_jobs WHERE enabled AND next_run_at IS NULL",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| {
            AppError::Internal(format!("failed to list unscheduled backup jobs: {e}"))
        })?;
        Ok(rows)
    }
}
