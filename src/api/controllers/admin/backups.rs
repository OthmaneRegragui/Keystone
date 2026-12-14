use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::api::extractors::AuthUser;
use crate::db::repos::backup_jobs::{BackupJobChanges, NewBackupJob};
use crate::db::repos::{BackupJobRepository, BucketRepository, UserRepository};
use crate::dto::*;
use crate::error::{AppError, AppResult};
use crate::utils::names::validate_component_name;
use crate::utils::schedule::{next_run_after_spec, parse_schedule_time};
use crate::AppState;

const MAX_JOB_NAME_LEN: usize = 200;
const MAX_TARGET_PATH_LEN: usize = 1024;

fn validate_job_name(name: &str) -> AppResult<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::Validation("job name is required".into()));
    }
    if name.chars().count() > MAX_JOB_NAME_LEN {
        return Err(AppError::Validation(format!(
            "job name must be at most {MAX_JOB_NAME_LEN} characters"
        )));
    }
    Ok(name.to_string())
}

async fn validate_buckets(state: &AppState, source: &str, target: &str) -> AppResult<()> {
    if source == target {
        return Err(AppError::Validation(
            "source and target buckets must be different".into(),
        ));
    }
    BucketRepository::find_by_name(state.db.pool(), source)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("source bucket '{source}' not found")))?;
    BucketRepository::find_by_name(state.db.pool(), target)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("target bucket '{target}' not found")))?;
    Ok(())
}

/// Normalize the destination folder inside the target bucket. Accepts the same
/// shapes as the mirror path field (`./backup-b1/`, `/backup-b1`, `a/b`) and
/// stores a clean `a/b`. A blank value defaults to `backup-<source bucket>` so
/// artifacts never dump loose files into the bucket root by accident.
fn validate_target_path(path: &str, source_bucket: &str) -> AppResult<String> {
    let path = path.trim();
    let path = path
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if path.is_empty() {
        return Ok(format!("backup-{source_bucket}"));
    }
    if path.len() > MAX_TARGET_PATH_LEN {
        return Err(AppError::Validation(format!(
            "target path must be at most {MAX_TARGET_PATH_LEN} characters"
        )));
    }
    let segments: Vec<&str> = path.split('/').collect();
    for segment in &segments {
        if segment.is_empty() {
            return Err(AppError::Validation(
                "target path contains an empty segment".into(),
            ));
        }
        validate_component_name(segment)
            .map_err(|e| AppError::Validation(format!("invalid target path: {e}")))?;
    }
    Ok(segments.join("/"))
}

fn validate_outputs(include_index: bool, include_zip: bool) -> AppResult<()> {
    if !include_index && !include_zip {
        return Err(AppError::Validation(
            "select at least one of the indexer or the ZIP archive".into(),
        ));
    }
    Ok(())
}

/// The owner must exist and be able to write into the target bucket; snapshot
/// files are created as that user's files, so the same upload permission the
/// file manager enforces has to hold here.
async fn validate_owner(
    state: &AppState,
    owner_user_id: &str,
    target_bucket: &str,
) -> AppResult<Uuid> {
    let id = Uuid::parse_str(owner_user_id.trim())
        .map_err(|_| AppError::Validation("owner_user_id is not a valid user id".into()))?;
    let user = UserRepository::find_by_id(state.db.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("user '{owner_user_id}' not found")))?;

    let accessible =
        BucketRepository::list_accessible_to_user(state.db.pool(), &id.to_string()).await?;
    if !accessible
        .iter()
        .any(|b| b.name == target_bucket && b.can_upload)
    {
        return Err(AppError::Validation(format!(
            "user '{}' does not have upload access to bucket '{}'",
            user.username, target_bucket
        )));
    }
    Ok(id)
}

/// Validate the repeat frequency, optional day and UTC start time. Returns the
/// normalised `(frequency, day)` pair where daily jobs always carry `None`.
fn validate_schedule(
    freq: &str,
    day: Option<i32>,
    schedule_time: &str,
) -> AppResult<(String, Option<i32>)> {
    let freq = freq.trim().to_ascii_lowercase();
    let time = parse_schedule_time(schedule_time).map_err(AppError::Validation)?;
    let _ = time;
    let day = match freq.as_str() {
        "daily" => None,
        "weekly" => match day {
            Some(d) if (0..=6).contains(&d) => Some(d),
            _ => {
                return Err(AppError::Validation(
                    "weekly schedule needs a weekday between 0 (Sunday) and 6 (Saturday)".into(),
                ))
            }
        },
        "monthly" => match day {
            Some(d) if (1..=31).contains(&d) => Some(d),
            _ => {
                return Err(AppError::Validation(
                    "monthly schedule needs a day of month between 1 and 31".into(),
                ))
            }
        },
        other => {
            return Err(AppError::Validation(format!(
                "schedule frequency '{other}' must be daily, weekly or monthly"
            )))
        }
    };
    Ok((freq, day))
}

fn schedule_next(
    freq: &str,
    day: Option<i32>,
    schedule_time: &str,
    enabled: bool,
) -> AppResult<Option<String>> {
    if !enabled {
        return Ok(None);
    }
    let next = next_run_after_spec(freq, day, schedule_time, Utc::now())
        .map_err(AppError::Validation)?;
    Ok(Some(next.to_rfc3339()))
}

pub(crate) fn artifact_name(source_bucket: &str, kind: &str) -> String {
    match kind {
        "index" => format!("{source_bucket}-index.json"),
        _ => format!("{source_bucket}.zip"),
    }
}

/// Folder name for one snapshot, e.g. `2026-12-10-11-11-15` (UTC). Each
/// successful run gets its own folder so dated snapshots accumulate instead of
/// overwriting the previous one.
pub(crate) fn run_folder_name(at: chrono::DateTime<Utc>) -> String {
    at.format("%Y-%m-%d-%H-%M-%S").to_string()
}

#[derive(Debug, Deserialize)]
pub struct BackupOwnersQuery {
    pub bucket: String,
}

/// GET /api/admin/backup-jobs/owners?bucket=name
/// Users that can own snapshot files in `bucket` (have upload access).
pub async fn list_backup_owners(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<BackupOwnersQuery>,
) -> AppResult<Json<Vec<BackupOwnerDto>>> {
    auth.require_admin()?;
    BucketRepository::find_by_name(state.db.pool(), &params.bucket)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket '{}' not found", params.bucket)))?;

    let users = BucketRepository::list_uploaders(state.db.pool(), &params.bucket).await?;
    Ok(Json(
        users
            .into_iter()
            .map(|(id, username)| BackupOwnerDto { id, username })
            .collect(),
    ))
}

/// GET /api/admin/backup-jobs
pub async fn list_backup_jobs(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> AppResult<Json<Vec<BackupJobDto>>> {
    auth.require_admin()?;
    let jobs = BackupJobRepository::list(state.db.pool()).await?;
    Ok(Json(jobs.into_iter().map(BackupJobDto::from).collect()))
}

/// POST /api/admin/backup-jobs
pub async fn create_backup_job(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(body): Json<CreateBackupJobRequest>,
) -> AppResult<Json<BackupJobDto>> {
    auth.require_admin()?;

    let name = validate_job_name(&body.name)?;
    validate_buckets(&state, &body.source_bucket, &body.target_bucket).await?;
    validate_outputs(body.include_index, body.include_zip)?;
    let owner_user_id =
        validate_owner(&state, &body.owner_user_id, &body.target_bucket).await?;
    let target_path = validate_target_path(&body.target_path, &body.source_bucket)?;
    let (schedule_freq, schedule_day) =
        validate_schedule(&body.schedule_freq, body.schedule_day, &body.schedule_time)?;
    let schedule_time = body.schedule_time.trim().to_string();
    let next_run_at = schedule_next(&schedule_freq, schedule_day, &schedule_time, body.enabled)?;

    let job = BackupJobRepository::create(
        state.db.pool(),
        NewBackupJob {
            id: Uuid::new_v4(),
            name,
            source_bucket: body.source_bucket.clone(),
            target_bucket: body.target_bucket.clone(),
            target_path,
            owner_user_id,
            include_index: body.include_index,
            include_zip: body.include_zip,
            skip_unchanged: body.skip_unchanged,
            schedule_freq,
            schedule_day,
            schedule_time,
            enabled: body.enabled,
            next_run_at,
        },
    )
    .await?;

    info!(
        "admin {} created backup job '{}' ({} -> {}, {} {:?} {})",
        auth.username,
        job.name,
        job.source_bucket,
        job.target_bucket,
        job.schedule_freq,
        job.schedule_day,
        job.schedule_time
    );
    Ok(Json(BackupJobDto::from(job)))
}

/// PUT /api/admin/backup-jobs/:id
pub async fn update_backup_job(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateBackupJobRequest>,
) -> AppResult<Json<BackupJobDto>> {
    auth.require_admin()?;

    let existing = BackupJobRepository::find_by_id(state.db.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup job {id} not found")))?;
    if existing.running {
        return Err(AppError::Conflict(
            "cannot edit a backup job while it is running".into(),
        ));
    }

    let name = validate_job_name(&body.name)?;
    validate_buckets(&state, &body.source_bucket, &body.target_bucket).await?;
    validate_outputs(body.include_index, body.include_zip)?;
    let owner_user_id =
        validate_owner(&state, &body.owner_user_id, &body.target_bucket).await?;
    let target_path = validate_target_path(&body.target_path, &body.source_bucket)?;
    let (schedule_freq, schedule_day) =
        validate_schedule(&body.schedule_freq, body.schedule_day, &body.schedule_time)?;
    let schedule_time = body.schedule_time.trim().to_string();
    let next_run_at = schedule_next(&schedule_freq, schedule_day, &schedule_time, body.enabled)?;

    let job = BackupJobRepository::update(
        state.db.pool(),
        id,
        BackupJobChanges {
            name,
            source_bucket: body.source_bucket,
            target_bucket: body.target_bucket,
            target_path,
            owner_user_id,
            include_index: body.include_index,
            include_zip: body.include_zip,
            skip_unchanged: body.skip_unchanged,
            schedule_freq,
            schedule_day,
            schedule_time,
            enabled: body.enabled,
            next_run_at,
        },
    )
    .await?
    .ok_or_else(|| AppError::NotFound(format!("backup job {id} not found")))?;

    info!("admin {} updated backup job '{}'", auth.username, job.name);
    Ok(Json(BackupJobDto::from(job)))
}

/// DELETE /api/admin/backup-jobs/:id
pub async fn delete_backup_job(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth.require_admin()?;

    let existing = BackupJobRepository::find_by_id(state.db.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup job {id} not found")))?;
    if existing.running {
        return Err(AppError::Conflict(
            "cannot delete a backup job while it is running".into(),
        ));
    }

    BackupJobRepository::delete(state.db.pool(), id).await?;
    info!(
        "admin {} deleted backup job '{}'",
        auth.username, existing.name
    );
    Ok(Json(MessageResponse {
        message: format!("backup job '{}' deleted", existing.name),
    }))
}

/// POST /api/admin/backup-jobs/:id/run
/// Re-arm the job for immediate execution. Disabled jobs run once without
/// being re-enabled.
pub async fn run_backup_job_now(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<BackupJobDto>> {
    auth.require_admin()?;

    // Claim synchronously so the response already reports `running = true`.
    // The admin UI relies on it to disable the job's controls and show the
    // progress bar until the worker clears the flag.
    let now = Utc::now().to_rfc3339();
    let claimed = BackupJobRepository::claim(state.db.pool(), id, &now).await?;
    let Some(job) = claimed else {
        return match BackupJobRepository::find_by_id(state.db.pool(), id).await? {
            Some(_) => Err(AppError::Conflict("backup job is already running".into())),
            None => Err(AppError::NotFound(format!("backup job {id} not found"))),
        };
    };

    let run_state = state.clone();
    tokio::spawn(async move {
        crate::utils::workers::backup::execute_claimed_job(&run_state, job).await;
    });

    let job = BackupJobRepository::find_by_id(state.db.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup job {id} not found")))?;

    info!(
        "admin {} started backup job '{}' immediately",
        auth.username, job.name
    );
    Ok(Json(BackupJobDto::from(job)))
}

/// GET /api/admin/backup-jobs/:id/artifacts/:kind
/// Stream the latest `index` or `zip` artifact from the target bucket.
pub async fn download_backup_artifact(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((id, kind)): Path<(Uuid, String)>,
) -> AppResult<Response<Body>> {
    auth.require_admin()?;

    let job = BackupJobRepository::find_by_id(state.db.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup job {id} not found")))?;

    let (path, content_type) = match kind.as_str() {
        "index" => (
            job.index_path.clone(),
            "application/json; charset=utf-8",
        ),
        "zip" => (job.zip_path.clone(), "application/zip"),
        other => {
            return Err(AppError::BadRequest(format!(
                "unknown backup artifact '{other}' (expected 'index' or 'zip')"
            )))
        }
    };

    let path = path.ok_or_else(|| {
        AppError::NotFound(format!(
            "backup job '{}' has no {} artifact yet",
            job.name, kind
        ))
    })?;

    let bucket = BucketRepository::find_by_name(state.db.pool(), &job.target_bucket)
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "target bucket '{}' not found",
                job.target_bucket
            ))
        })?;

    let data = {
        let storage = state.storage.read().await;
        let backend = storage.get(&bucket.name).ok_or_else(|| {
            AppError::Internal(format!(
                "storage backend '{}' not found",
                bucket.name
            ))
        })?;
        backend
            .get(&path)
            .await
            .map_err(|e| AppError::Storage(e.to_string()))?
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "artifact '{}' is missing from bucket '{}'",
                    path, bucket.name
                ))
            })?
    };

    let filename = path.rsplit('/').next().unwrap_or("backup");
    let mut headers = HeaderMap::new();
    headers.insert(
        "content-type",
        content_type
            .parse()
            .map_err(|_| AppError::Internal("invalid content-type header".into()))?,
    );
    headers.insert(
        "content-disposition",
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .map_err(|_| AppError::Internal("invalid content-disposition header".into()))?,
    );

    Ok((StatusCode::OK, headers, Body::from(data)).into_response())
}
