use chrono::{DateTime, Utc};
use sqlx::FromRow;
use uuid::Uuid;

use crate::models::BackupJob;

#[derive(Debug, Clone, FromRow)]
pub struct BackupJobRow {
    pub id: String,
    pub name: String,
    pub source_bucket: String,
    pub target_bucket: String,
    pub target_path: String,
    pub owner_user_id: Option<String>,
    /// `None` on queries that do not join the users table (e.g. scheduler
    /// polls); the display DTO fills it from a joined select.
    #[sqlx(default)]
    pub owner_username: Option<String>,
    pub include_index: bool,
    pub include_zip: bool,
    pub skip_unchanged: bool,
    pub schedule_freq: String,
    pub schedule_day: Option<i32>,
    pub schedule_time: String,
    pub enabled: bool,
    pub running: bool,
    pub running_since: Option<String>,
    pub last_run_at: Option<String>,
    pub last_finished_at: Option<String>,
    pub next_run_at: Option<String>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_files_count: i32,
    pub last_source_bytes: i64,
    pub last_signature: Option<String>,
    pub index_path: Option<String>,
    pub index_size: Option<i64>,
    pub index_hash: Option<String>,
    pub zip_path: Option<String>,
    pub zip_size: Option<i64>,
    pub zip_hash: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn parse_dt(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("invalid datetime in database")
        .with_timezone(&Utc)
}

fn parse_optional_dt(value: Option<String>) -> Option<DateTime<Utc>> {
    value.as_deref().map(parse_dt)
}

impl From<BackupJobRow> for BackupJob {
    fn from(row: BackupJobRow) -> Self {
        Self {
            id: Uuid::parse_str(&row.id).expect("invalid uuid in database"),
            name: row.name,
            source_bucket: row.source_bucket,
            target_bucket: row.target_bucket,
            target_path: row.target_path,
            owner_user_id: row
                .owner_user_id
                .as_deref()
                .map(|id| Uuid::parse_str(id).expect("invalid uuid in database")),
            owner_username: row.owner_username,
            include_index: row.include_index,
            include_zip: row.include_zip,
            skip_unchanged: row.skip_unchanged,
            schedule_freq: row.schedule_freq,
            schedule_day: row.schedule_day,
            schedule_time: row.schedule_time,
            enabled: row.enabled,
            running: row.running,
            last_run_at: parse_optional_dt(row.last_run_at),
            last_finished_at: parse_optional_dt(row.last_finished_at),
            next_run_at: parse_optional_dt(row.next_run_at),
            last_status: row.last_status,
            last_error: row.last_error,
            last_files_count: row.last_files_count,
            last_source_bytes: row.last_source_bytes,
            last_signature: row.last_signature,
            index_path: row.index_path,
            index_size: row.index_size,
            index_hash: row.index_hash,
            zip_path: row.zip_path,
            zip_size: row.zip_size,
            zip_hash: row.zip_hash,
            created_at: parse_dt(&row.created_at),
            updated_at: parse_dt(&row.updated_at),
        }
    }
}
