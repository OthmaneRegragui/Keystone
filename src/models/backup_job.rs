use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// An admin-managed scheduled backup job. Each run writes a snapshot of
/// `source_bucket` into `target_bucket` as an indexer (JSON) and/or a ZIP
/// archive. Artifacts are stored as files in `owner_user_id`'s file manager,
/// under `target_path/<YYYY-MM-DD-HH-MM-SS>/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupJob {
    pub id: Uuid,
    pub name: String,
    pub source_bucket: String,
    pub target_bucket: String,
    /// '/'-separated folder chain inside the target bucket. Empty means root.
    pub target_path: String,
    /// User whose file manager owns the generated snapshot files. That user
    /// must have upload access to `target_bucket`.
    pub owner_user_id: Option<Uuid>,
    /// Display name of the owner, filled by the repository's joined queries.
    pub owner_username: Option<String>,
    pub include_index: bool,
    pub include_zip: bool,
    /// When true, a run whose source fingerprint matches the previous one
    /// leaves the existing artifacts untouched.
    pub skip_unchanged: bool,
    /// `daily`, `weekly` or `monthly`.
    pub schedule_freq: String,
    /// Weekday 0…6 (Sunday = 0) for weekly jobs, day of month 1…31 for monthly
    /// jobs, `None` for daily.
    pub schedule_day: Option<i32>,
    /// UTC start time in `HH:MM` form.
    pub schedule_time: String,
    pub enabled: bool,
    pub running: bool,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_finished_at: Option<DateTime<Utc>>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_files_count: i32,
    pub last_source_bytes: i64,
    /// Fingerprint of the source bucket at the last successful run.
    pub last_signature: Option<String>,
    pub index_path: Option<String>,
    pub index_size: Option<i64>,
    pub index_hash: Option<String>,
    pub zip_path: Option<String>,
    pub zip_size: Option<i64>,
    pub zip_hash: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
