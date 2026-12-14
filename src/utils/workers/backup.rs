use std::io::{Read, Seek};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::{Duration as ChronoDuration, Utc};
use tokio::sync::broadcast;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::api::controllers::admin::backups::{artifact_name, run_folder_name};
use crate::api::controllers::admin::exports;
use crate::api::controllers::admin::imports::ensure_blob_in_backend;
use crate::db::repos::backup_jobs::BackupCompletion;
use crate::db::repos::{
    BackupJobRepository, BucketRepository, FileRepository, FolderRepository,
    StorageObjectRepository, UserFileRepository, UserRepository,
};
use crate::db::rows::{CreateStorageObjectData, FileRecord, FolderRecord, UserFileRecord};
use crate::dto::{BucketExportFileDto, BucketIndexExportDto};
use crate::error::{AppError, AppResult};
use crate::models::{BackupJob, Bucket, User};
use crate::storage::layout::{blake3_key, native_key};
use crate::utils::hashing::blake3::hash_bytes;
use crate::utils::names::validate_component_name;
use crate::utils::schedule::next_run_after_spec;
use crate::AppState;

const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// A job running longer than this is considered abandoned (e.g. the process
/// was killed) and is released so the next scheduled run can proceed.
const STALE_RUNNING_AFTER_HOURS: i64 = 12;
/// How many one-second steps to try when a snapshot folder name is taken.
const MAX_RUN_FOLDER_ATTEMPTS: i64 = 120;

pub struct BackupStats {
    pub files_count: i32,
    pub source_bytes: i64,
    pub signature: String,
    pub skipped: bool,
    pub index: Option<ArtifactMeta>,
    pub zip: Option<ArtifactMeta>,
}

pub struct ArtifactMeta {
    pub path: String,
    pub size: i64,
    pub hash: String,
}

/// Background scheduler for admin-managed backup jobs. One job at a time is
/// executed sequentially to keep disk/network load predictable.
pub async fn run_backup_scheduler(state: Arc<AppState>, mut shutdown: broadcast::Receiver<()>) {
    info!("backup scheduler started (poll interval {:?})", POLL_INTERVAL);

    let pool = state.db.pool();
    match BackupJobRepository::reset_running(pool).await {
        Ok(n) if n > 0 => info!("released {n} backup job(s) left running by a previous process"),
        Ok(_) => {}
        Err(e) => error!("failed to reset running backup jobs at startup: {e}"),
    }

    // Jobs created before the scheduler existed may lack a next run time.
    match BackupJobRepository::list_enabled_without_next_run(pool).await {
        Ok(jobs) => {
            for (id, freq, day, schedule) in jobs {
                let Ok(id) = uuid::Uuid::parse_str(&id) else {
                    continue;
                };
                match next_run_after_spec(&freq, day, &schedule, Utc::now()) {
                    Ok(next) => {
                        let _ = BackupJobRepository::set_next_run_at(
                            pool,
                            id,
                            Some(&next.to_rfc3339()),
                        )
                        .await;
                    }
                    Err(e) => warn!(
                        "backup job {id} has an invalid schedule '{freq} {day:?} {schedule}': {e}"
                    ),
                }
            }
        }
        Err(e) => error!("failed to schedule existing backup jobs: {e}"),
    }

    // Run a tick immediately so a job that became due while the server was
    // down does not wait for the first interval.
    if let Err(e) = tick(&state).await {
        error!("backup scheduler tick failed: {e}");
    }

    loop {
        tokio::select! {
            _ = tokio::time::sleep(POLL_INTERVAL) => {
                if let Err(e) = tick(&state).await {
                    error!("backup scheduler tick failed: {e}");
                }
            }
            _ = shutdown.recv() => {
                info!("backup scheduler shutting down");
                break;
            }
        }
    }
}

async fn tick(state: &Arc<AppState>) -> Result<(), String> {
    let pool = state.db.pool();

    // Release jobs whose worker disappeared without finishing.
    let cutoff = (Utc::now() - ChronoDuration::hours(STALE_RUNNING_AFTER_HOURS)).to_rfc3339();
    if let Ok(n) = BackupJobRepository::reset_stale_running(pool, &cutoff).await {
        if n > 0 {
            warn!("released {n} stale running backup job(s)");
        }
    }

    let now = Utc::now().to_rfc3339();
    let due = BackupJobRepository::list_due(pool, &now)
        .await
        .map_err(|e| format!("failed to list due backup jobs: {e}"))?;

    for job in due {
        let claimed = BackupJobRepository::claim(pool, job.id, &Utc::now().to_rfc3339())
            .await
            .map_err(|e| format!("failed to claim backup job {}: {e}", job.id))?;
        if let Some(job) = claimed {
            execute_claimed_job(state, job).await;
        }
    }

    Ok(())
}

pub async fn execute_claimed_job(state: &Arc<AppState>, job: BackupJob) {
    // Scheduled runs and "Run now" tasks all go through this function, so the
    // lock keeps them strictly sequential even when a manual run is spawned
    // while the scheduler is busy with another job.
    let _run_guard = state.backup_lock.lock().await;

    info!(
        "backup job '{}' started ({} -> {})",
        job.name, job.source_bucket, job.target_bucket
    );

    let result = run_backup(state, &job).await;
    let finished = Utc::now();
    let next_run_at = if job.enabled {
        next_run_after_spec(&job.schedule_freq, job.schedule_day, &job.schedule_time, finished)
            .ok()
            .map(|d| d.to_rfc3339())
    } else {
        None
    };

    let pool = state.db.pool();
    match result {
        Ok(stats) => {
            let status = if stats.skipped { "skipped" } else { "success" };

            // A run that did not rewrite a kind (skipped, or the kind is
            // disabled) must not lose the metadata of the artifact on disk.
            let (index_path, index_size, index_hash) = if !job.include_index {
                (None, None, None)
            } else if let Some(meta) = &stats.index {
                (Some(meta.path.as_str()), Some(meta.size), Some(meta.hash.as_str()))
            } else {
                (
                    job.index_path.as_deref(),
                    job.index_size,
                    job.index_hash.as_deref(),
                )
            };
            let (zip_path, zip_size, zip_hash) = if !job.include_zip {
                (None, None, None)
            } else if let Some(meta) = &stats.zip {
                (Some(meta.path.as_str()), Some(meta.size), Some(meta.hash.as_str()))
            } else {
                (
                    job.zip_path.as_deref(),
                    job.zip_size,
                    job.zip_hash.as_deref(),
                )
            };

            let completion = BackupCompletion {
                status,
                error: None,
                files_count: stats.files_count,
                source_bytes: stats.source_bytes,
                signature: Some(&stats.signature),
                index_path,
                index_size,
                index_hash,
                zip_path,
                zip_size,
                zip_hash,
                next_run_at: next_run_at.as_deref(),
            };
            let _ = BackupJobRepository::finish(pool, job.id, completion).await;

            if stats.skipped {
                info!(
                    "backup job '{}' skipped: source bucket unchanged ({} files)",
                    job.name, stats.files_count
                );
            } else {
                info!(
                    "backup job '{}' finished: {} files, {} bytes",
                    job.name, stats.files_count, stats.source_bytes
                );
            }
        }
        Err(e) => {
            let message = e.to_string();
            // Preserve the previous artifacts and fingerprint; only the status
            // changes so the next run can retry against the last good snapshot.
            let completion = BackupCompletion {
                status: "error",
                error: Some(&message),
                files_count: job.last_files_count,
                source_bytes: job.last_source_bytes,
                signature: job.last_signature.as_deref(),
                index_path: job.index_path.as_deref(),
                index_size: job.index_size,
                index_hash: job.index_hash.as_deref(),
                zip_path: job.zip_path.as_deref(),
                zip_size: job.zip_size,
                zip_hash: job.zip_hash.as_deref(),
                next_run_at: next_run_at.as_deref(),
            };
            let _ = BackupJobRepository::finish(pool, job.id, completion).await;
            error!("backup job '{}' failed: {}", job.name, message);
        }
    }
}

pub async fn run_backup(state: &Arc<AppState>, job: &BackupJob) -> AppResult<BackupStats> {
    let pool = state.db.pool();

    // Buckets can be renamed/deleted between scheduling and execution.
    let source = BucketRepository::find_by_name(pool, &job.source_bucket)
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!("source bucket '{}' not found", job.source_bucket))
        })?;
    let target = BucketRepository::find_by_name(pool, &job.target_bucket)
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!("target bucket '{}' not found", job.target_bucket))
        })?;

    // Snapshot artifacts are regular files in the owner's file manager, so the
    // job must resolve a real user with current upload access to the bucket.
    let owner_id = job.owner_user_id.ok_or_else(|| {
        AppError::Validation("backup job has no owner user; edit it and pick one".into())
    })?;
    let owner = UserRepository::find_by_id(pool, owner_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup owner user '{owner_id}' not found")))?;
    let accessible =
        BucketRepository::list_accessible_to_user(pool, &owner_id.to_string()).await?;
    if !accessible
        .iter()
        .any(|b| b.name == job.target_bucket && b.can_upload)
    {
        return Err(AppError::Forbidden(format!(
            "user '{}' no longer has upload access to bucket '{}'",
            owner.username, job.target_bucket
        )));
    }

    // The index document doubles as the change fingerprint: it lists every
    // active file (name, folder, hash, size), so comparing it across runs
    // detects additions, removals, renames and content replacements.
    let index = exports::build_bucket_index(state, &job.source_bucket).await?;
    let files_count = index
        .users
        .iter()
        .map(|u| u.files.len())
        .sum::<usize>() as i32;
    let source_bytes = index
        .users
        .iter()
        .flat_map(|u| u.files.iter())
        .map(|f| f.size)
        .sum::<i64>();
    // Include the destination in the fingerprint so editing the owner, target
    // bucket, folder or artifact selection forces a fresh snapshot even when
    // the source content is unchanged.
    let signature = job_signature(&source_signature(&index), job);

    let backend = {
        let storage = state.storage.read().await;
        storage.get(&target.name).ok_or_else(|| {
            AppError::Internal(format!(
                "storage backend '{}' not found",
                target.name
            ))
        })?
    };

    // Skip only when the source and destination fingerprint matches and the
    // recorded artifacts are still present in the target backend.
    if job.skip_unchanged
        && job.last_signature.as_deref() == Some(signature.as_str())
        && artifacts_present(state, &backend, job).await?
    {
        return Ok(BackupStats {
            files_count,
            source_bytes,
            signature,
            skipped: true,
            index: None,
            zip: None,
        });
    }

    // Build the artifact payloads before touching the file manager, so a
    // failure while serializing or packing does not leave an empty dated
    // snapshot folder behind.
    let index_bytes = if job.include_index {
        Some(Bytes::from(serde_json::to_vec_pretty(&index).map_err(|e| {
            AppError::Internal(format!("failed to serialize backup index: {e}"))
        })?))
    } else {
        None
    };
    let zip_bytes = if job.include_zip {
        Some(build_zip_bytes(state, &source).await?)
    } else {
        None
    };

    // Resolve (and create/revive) the configured folder chain in the owner's
    // file manager. `base_id` is the parent of the dated snapshot folder.
    let base_segments: Vec<&str> = if job.target_path.is_empty() {
        Vec::new()
    } else {
        job.target_path.split('/').collect()
    };
    let base_id = ensure_folder_chain(&state, owner_id, &target.name, &base_segments).await?;

    // One folder per successful run, named with the UTC time. If a run already
    // created that exact folder (same second), advance the timestamp so
    // snapshots never overwrite each other.
    let mut at = Utc::now();
    let (run_folder, run_folder_id) = loop {
        let name = run_folder_name(at);
        if FolderRepository::find_by_name_including_deleted(
            pool,
            owner_id,
            &target.name,
            base_id,
            &name,
        )
        .await?
        .is_none()
        {
            let folder = FolderRepository::create(
                pool,
                FolderRecord::new(
                    owner_id,
                    target.name.clone(),
                    name.clone(),
                    base_id,
                ),
            )
            .await?;
            break (name, folder.id);
        }
        at += ChronoDuration::seconds(1);
        if (at - Utc::now()).num_seconds() > MAX_RUN_FOLDER_ATTEMPTS {
            return Err(AppError::Internal(
                "could not find a free backup snapshot folder name".into(),
            ));
        }
    };

    let mut folder_names: Vec<String> = base_segments.iter().map(|s| s.to_string()).collect();
    folder_names.push(run_folder.clone());

    let mut index_meta = None;
    if let Some(bytes) = index_bytes {
        let file_name = artifact_name(&job.source_bucket, "index");
        index_meta = Some(
            store_snapshot_file(
                state,
                &target,
                &owner,
                &folder_names,
                run_folder_id,
                &file_name,
                "application/json",
                bytes,
            )
            .await?,
        );
    }

    let mut zip_meta = None;
    if let Some(bytes) = zip_bytes {
        let file_name = artifact_name(&job.source_bucket, "zip");
        zip_meta = Some(
            store_snapshot_file(
                state,
                &target,
                &owner,
                &folder_names,
                run_folder_id,
                &file_name,
                "application/zip",
                bytes,
            )
            .await?,
        );
    }

    Ok(BackupStats {
        files_count,
        source_bytes,
        signature,
        skipped: false,
        index: index_meta,
        zip: zip_meta,
    })
}

/// Ensure every folder segment exists in `owner`'s tree in the target bucket,
/// reviving soft-deleted folders instead of colliding with the unique index.
/// Returns the deepest folder id (`None` for the bucket root).
async fn ensure_folder_chain(
    state: &Arc<AppState>,
    owner_id: Uuid,
    bucket_name: &str,
    segments: &[&str],
) -> AppResult<Option<Uuid>> {
    let pool = state.db.pool();
    let mut parent: Option<Uuid> = None;

    for segment in segments {
        validate_component_name(segment)
            .map_err(|e| AppError::Validation(format!("invalid target path: {e}")))?;

        let folder = match FolderRepository::find_by_name_including_deleted(
            pool,
            owner_id,
            bucket_name,
            parent,
            segment,
        )
        .await?
        {
            Some(folder) => {
                if folder.deleted_at.is_some() {
                    FolderRepository::restore(pool, folder.id).await?;
                }
                folder
            }
            None => {
                FolderRepository::create(
                    pool,
                    FolderRecord::new(
                        owner_id,
                        bucket_name.to_string(),
                        segment.to_string(),
                        parent,
                    ),
                )
                .await?
            }
        };
        parent = Some(folder.id);
    }

    Ok(parent)
}

/// Write one snapshot artifact as a regular file owned by `owner` in the
/// target bucket, returning the physical storage key for admin downloads and
/// the skip check.
async fn store_snapshot_file(
    state: &Arc<AppState>,
    target: &Bucket,
    owner: &User,
    folder_names: &[String],
    folder_id: Uuid,
    file_name: &str,
    mime_type: &str,
    data: Bytes,
) -> AppResult<ArtifactMeta> {
    let pool = state.db.pool();
    let hash = hash_bytes(&data).await;

    let (file, storage_key, created_file_row) = if target.uses_blake3() {
        // Content-addressed dedup: a bucket keeps one physical copy per hash,
        // and each snapshot adds its own logical reference to it.
        let (file, created) =
            ensure_blob_in_backend(state, &target.name, &hash, &data, Some(mime_type)).await?;
        let key = blake3_key(&hash)?;
        if !created {
            FileRepository::update_ref_count(pool, file.id, 1).await?;
        }
        (file, key, created)
    } else {
        // Native layout stores at the human-readable path. The dated folder is
        // unique, so this should never overwrite an existing snapshot.
        let key = native_key(&owner.username, folder_names, file_name)?;
        if StorageObjectRepository::find_by_backend_and_path(pool, &target.name, &key)
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(format!(
                "a file named '{file_name}' already exists in this snapshot folder"
            )));
        }
        {
            let storage = state.storage.read().await;
            let backend = storage.get(&target.name).ok_or_else(|| {
                AppError::Internal(format!("storage backend '{}' not found", target.name))
            })?;
            backend
                .put(&key, data.clone())
                .await
                .map_err(|e| AppError::Storage(e.to_string()))?;
        }
        let record = FileRecord::new_native(
            hash.clone(),
            file_name.to_string(),
            Some(mime_type.to_string()),
            data.len() as i64,
        );
        let file = FileRepository::create_native(pool, record).await?;
        StorageObjectRepository::create(
            pool,
            CreateStorageObjectData {
                file_id: file.id,
                backend: target.name.clone(),
                storage_path: key.clone(),
            },
        )
        .await?;
        (file, key, true)
    };

    let user_file = UserFileRecord {
        id: Uuid::new_v4(),
        user_id: owner.id,
        file_id: file.id,
        original_name: file_name.to_string(),
        mime_type: Some(mime_type.to_string()),
        bucket_name: Some(target.name.clone()),
        folder_id: Some(folder_id),
    };

    if let Err(e) = UserFileRepository::create(pool, user_file).await {
        // Undo the extra reference taken above; a freshly created `files` row is
        // left to the orphan cleanup path.
        if !created_file_row {
            let _ = FileRepository::update_ref_count(pool, file.id, -1).await;
        }
        return Err(e);
    }

    Ok(ArtifactMeta {
        path: storage_key,
        size: data.len() as i64,
        hash,
    })
}

/// Fingerprint of source contents plus the destination configuration. Changing
/// the owner, bucket, folder or selected artifacts invalidates the skip.
fn job_signature(source_signature: &str, job: &BackupJob) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"source\0");
    hasher.update(source_signature.as_bytes());
    hasher.update(b"\0destination\0");
    hasher.update(job.target_bucket.as_bytes());
    hasher.update(b"\0owner\0");
    if let Some(owner) = job.owner_user_id {
        hasher.update(owner.as_bytes());
    }
    hasher.update(b"\0path\0");
    hasher.update(job.target_path.as_bytes());
    hasher.update(b"\0artifacts\0");
    hasher.update(&[job.include_index as u8, job.include_zip as u8]);
    hasher.finalize().to_hex().to_string()
}

/// Whether the recorded artifacts are still usable for a skip: the blob must
/// exist in the target backend AND still be linked as an active file of the
/// owner in the target bucket. Otherwise a deletion from the file manager would
/// make a "no changes" run leave the job pointing at an invisible snapshot.
async fn artifacts_present(
    state: &Arc<AppState>,
    backend: &Arc<dyn crate::utils::traits::StorageBackend>,
    job: &BackupJob,
) -> AppResult<bool> {
    let owner_id = match job.owner_user_id {
        Some(id) => id,
        None => return Ok(false),
    };

    for (required, path) in [
        (job.include_index, job.index_path.as_deref()),
        (job.include_zip, job.zip_path.as_deref()),
    ] {
        if !required {
            continue;
        }
        let Some(path) = path else { return Ok(false) };
        if !backend.exists(path).await? {
            return Ok(false);
        }
        if !UserFileRepository::exists_active_in_bucket_at_path(
            state.db.pool(),
            owner_id,
            &job.target_bucket,
            path,
        )
        .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Build the ZIP artifact in a temporary file, then hand it back as bytes for
/// the storage backend. Mirrors the admin export archive: it walks the bucket's
/// physical storage tree and roots entries at the bucket's path relative to a
/// configured storage root.
async fn build_zip_bytes(state: &Arc<AppState>, bucket: &Bucket) -> AppResult<Bytes> {
    let mut tmp = tempfile::NamedTempFile::new()
        .map_err(|e| AppError::Internal(format!("cannot create backup temp file: {e}")))?;
    let zip_root = exports::bucket_zip_root(
        &state.config.storage.local_paths,
        &bucket.path,
        &bucket.name,
    );
    exports::write_bucket_zip(&bucket.path, &zip_root, tmp.as_file_mut()).await?;

    tmp.as_file_mut()
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|e| AppError::Internal(format!("cannot rewind backup archive: {e}")))?;
    let mut buf = Vec::new();
    tmp.as_file_mut()
        .read_to_end(&mut buf)
        .map_err(|e| AppError::Internal(format!("cannot read backup archive: {e}")))?;
    Ok(Bytes::from(buf))
}

/// Deterministic fingerprint of the index document, ignoring its timestamp.
/// Files and folders are sorted so database ordering cannot cause a false
/// "changed" result.
fn source_signature(index: &BucketIndexExportDto) -> String {
    let mut hasher = blake3::Hasher::new();
    for user in &index.users {
        hasher.update(b"user\0");
        hasher.update(user.username.as_bytes());
        hasher.update(b"\0");

        let mut folders: Vec<&str> = user
            .folders
            .iter()
            .map(|f| f.full_path.as_str())
            .collect();
        folders.sort_unstable();
        for path in folders {
            hasher.update(b"dir\0");
            hasher.update(path.as_bytes());
            hasher.update(b"\0");
        }

        let mut files: Vec<&BucketExportFileDto> = user.files.iter().collect();
        files.sort_by(|a, b| {
            (
                a.folder.as_deref().unwrap_or(""),
                a.name.as_str(),
                a.hash.as_str(),
            )
                .cmp(&(
                    b.folder.as_deref().unwrap_or(""),
                    b.name.as_str(),
                    b.hash.as_str(),
                ))
        });
        for file in files {
            hasher.update(b"file\0");
            hasher.update(file.name.as_bytes());
            hasher.update(b"\0");
            if let Some(folder) = &file.folder {
                hasher.update(folder.as_bytes());
            }
            hasher.update(b"\0");
            hasher.update(file.hash.as_bytes());
            hasher.update(b"\0");
            hasher.update(file.size.to_string().as_bytes());
            hasher.update(b"\0");
        }
    }
    hasher.finalize().to_hex().to_string()
}
