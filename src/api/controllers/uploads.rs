//! Resumable chunked uploads.
//!
//! Large files are split into fixed-size chunks by the client so each HTTP
//! request stays below reverse-proxy per-request limits (Cloudflare Tunnel
//! caps a single request at ~100 MB). Chunks are streamed to a per-session
//! staging directory; completion assembles them while computing the file's
//! blake3 hash and feeds the staged file into the same finalization pipeline
//! used by the single-request upload endpoint.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::Json;
use chrono::{Duration as ChronoDuration, Utc};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::api::controllers::files::{
    finalize_upload, resolve_mime_type, resolve_upload_target, sanitize_mime_type,
    ConflictMode, FinalizeUploadInput,
};
use crate::api::extractors::{AuthUser, BotCapability};
use crate::api::dto::*;
use crate::db::repos::{
    FileRepository, UploadSessionRepository, UserFileRepository, UserRepository,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    UploadSession, UPLOAD_STATUS_ACTIVE, UPLOAD_STATUS_COMPLETING,
};
use crate::utils::hashing::blake3::Blake3Hasher;
use crate::utils::names::validate_component_name;
use crate::AppState;

/// Minimum chunk size a client may request (64 KiB) — small enough for tests
/// and slow links, large enough to keep request overhead negligible.
const MIN_CHUNK_SIZE: u64 = 64 * 1024;
/// Upper bound on the number of chunks per session.
const MAX_TOTAL_CHUNKS: u64 = 100_000;
/// Sliding inactivity expiry for an upload session.
const SESSION_TTL_HOURS: i64 = 24;
/// Copy buffer used while assembling chunks.
const ASSEMBLE_BUFFER_BYTES: usize = 64 * 1024;
/// Cap on the optional JSON body of a complete request.
const MAX_COMPLETE_BODY_BYTES: usize = 16 * 1024;

fn session_dir(state: &AppState, session_id: Uuid) -> PathBuf {
    state
        .config
        .storage
        .upload_staging_root()
        .join(session_id.to_string())
}

fn chunk_file_name(index: u32) -> String {
    format!("chunk-{index:08}.bin")
}

fn session_expiry(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    now + ChronoDuration::hours(SESSION_TTL_HOURS)
}

async fn find_owned_session(
    state: &AppState,
    auth_user: &AuthUser,
    id: Uuid,
) -> AppResult<UploadSession> {
    UploadSessionRepository::find_by_id_for_user(state.db.pool(), id, auth_user.user_id)
        .await?
        .ok_or_else(|| AppError::NotFound("upload session not found".into()))
}

async fn completed_response(
    state: &AppState,
    session: &UploadSession,
) -> AppResult<UploadResponse> {
    let user_file_id = session.completed_user_file_id.ok_or_else(|| {
        AppError::Internal("completed upload session has no file reference".into())
    })?;
    let user_file = UserFileRepository::find_by_id(state.db.pool(), user_file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("uploaded file no longer exists".into()))?;
    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("uploaded file data not found".into()))?;
    Ok(UploadResponse {
        file: file_dto_from_user_file(&user_file, &file),
        duplicate: session.completed_duplicate,
    })
}

/// `POST /api/files/uploads` — create a resumable upload session.
pub async fn create_upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(req): Json<CreateUploadRequest>,
) -> AppResult<Json<UploadSessionResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    let name = req.name.trim().to_string();
    validate_component_name(&name)
        .map_err(|e| AppError::BadRequest(format!("invalid file name: {e}")))?;

    if req.size <= 0 {
        return Err(AppError::BadRequest("empty file".into()));
    }
    let total_size = u64::try_from(req.size)
        .map_err(|_| AppError::BadRequest("invalid file size".into()))?;
    let limits = state.upload_limits().await?;
    let max_upload = limits.max_upload_size_bytes();
    if total_size > max_upload {
        return Err(AppError::BadRequest(format!(
            "file exceeds maximum allowed size ({} bytes)",
            max_upload
        )));
    }

    let max_chunk = limits.upload_chunk_size_bytes().max(MIN_CHUNK_SIZE);
    let chunk_size = req
        .chunk_size
        .unwrap_or(max_chunk)
        .clamp(MIN_CHUNK_SIZE, max_chunk);
    let total_chunks_u64 = total_size.div_ceil(chunk_size);
    if total_chunks_u64 == 0 || total_chunks_u64 > MAX_TOTAL_CHUNKS {
        return Err(AppError::BadRequest(format!(
            "file requires too many chunks (maximum {MAX_TOTAL_CHUNKS})"
        )));
    }
    let total_chunks = u32::try_from(total_chunks_u64)
        .map_err(|_| AppError::BadRequest("file requires too many chunks".into()))?;

    let folder_uuid = match req.folder_id.as_deref() {
        Some(fid) => Some(
            Uuid::parse_str(fid)
                .map_err(|_| AppError::BadRequest("invalid folder_id".into()))?,
        ),
        None => None,
    };

    // Fail fast on quota/access problems before the client uploads any bytes.
    let user = UserRepository::find_by_id(state.db.pool(), auth_user.user_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("user not found".into()))?;
    if !user.has_storage_available(req.size) {
        return Err(AppError::BadRequest("storage quota exceeded".into()));
    }
    let target = resolve_upload_target(&state, &auth_user, req.bucket.as_deref(), folder_uuid).await?;
    let resolved_bucket = target.backend_name;

    let mut conflict_mode = req
        .on_conflict
        .as_deref()
        .map(ConflictMode::parse)
        .unwrap_or(ConflictMode::Rename);
    if req.overwrite {
        conflict_mode = ConflictMode::Overwrite;
    }

    let mime_type = resolve_mime_type(
        req.mime_type.and_then(sanitize_mime_type),
        Some(&name),
    );

    let now = Utc::now();
    let session = UploadSession::new_active(
        auth_user.user_id,
        name,
        mime_type,
        Some(resolved_bucket),
        folder_uuid,
        conflict_mode.as_str(),
        req.size,
        chunk_size,
        total_chunks,
        now,
        session_expiry(now),
    );

    let dir = session_dir(&state, session.id);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        AppError::Storage(format!("failed to create upload staging directory: {e}"))
    })?;
    if let Err(e) = UploadSessionRepository::create(state.db.pool(), &session).await {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(e);
    }

    Ok(Json(UploadSessionResponse {
        id: session.id,
        name: session.original_name,
        size: session.total_size,
        chunk_size: session.chunk_size,
        total_chunks: session.total_chunks,
        status: session.status,
        received_chunks: Vec::new(),
        received_bytes: 0,
        expires_at: session.expires_at,
        mime_type: session.mime_type,
        bucket_name: session.bucket_name,
        folder_id: session.folder_id,
        file: None,
        duplicate: None,
    }))
}

/// `PUT /api/files/uploads/:id/chunks/:index` — upload one raw chunk.
pub async fn upload_chunk(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path((id, index)): Path<(Uuid, u32)>,
    body: Body,
) -> AppResult<Json<UploadChunkResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    let session = find_owned_session(&state, &auth_user, id).await?;
    let now = Utc::now();
    if session.is_expired(now) {
        return Err(AppError::Conflict("upload session expired".into()));
    }
    if session.is_completed() {
        return Err(AppError::Conflict(
            "upload session is already completed".into(),
        ));
    }
    if !session.is_active() {
        return Err(AppError::Conflict(
            "upload session is currently being completed".into(),
        ));
    }
    let expected = session
        .chunk_len(index)
        .ok_or_else(|| AppError::BadRequest("chunk index out of range".into()))?;

    let dir = session_dir(&state, session.id);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        AppError::Storage(format!("failed to create upload staging directory: {e}"))
    })?;
    let tmp_path = dir.join(format!("chunk-{index:08}.tmp-{}", Uuid::new_v4()));
    let final_path = dir.join(chunk_file_name(index));

    let mut file = tokio::fs::File::create(&tmp_path).await.map_err(|e| {
        AppError::Storage(format!("failed to create chunk staging file: {e}"))
    })?;
    let mut hasher = Blake3Hasher::new();
    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    let mut stream_error: Option<AppError> = None;
    while let Some(part) = stream.next().await {
        let bytes = match part {
            Ok(b) => b,
            Err(e) => {
                stream_error = Some(AppError::BadRequest(format!(
                    "failed to read chunk body: {e}"
                )));
                break;
            }
        };
        written = written.saturating_add(bytes.len() as u64);
        if written > expected {
            stream_error = Some(AppError::BadRequest(format!(
                "chunk {index} exceeds expected size of {expected} bytes"
            )));
            break;
        }
        hasher.update(&bytes);
        if let Err(e) = file.write_all(&bytes).await {
            stream_error = Some(AppError::Storage(format!(
                "failed to write chunk staging file: {e}"
            )));
            break;
        }
    }
    let flush_result = file.flush().await;
    drop(file);
    if let Some(err) = stream_error {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    flush_result.map_err(|e| {
        AppError::Storage(format!("failed to flush chunk staging file: {e}"))
    })?;
    if written != expected {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::BadRequest(format!(
            "chunk {index} has {written} bytes, expected {expected} bytes"
        )));
    }

    if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(AppError::Storage(format!(
            "failed to commit chunk staging file: {e}"
        )));
    }

    // Refresh the inactivity expiry. If this fails the session was expired,
    // cancelled or moved to completion while the body was streaming.
    let now = Utc::now();
    let touched = UploadSessionRepository::touch(
        state.db.pool(),
        session.id,
        now,
        session_expiry(now),
    )
    .await?;
    if !touched {
        let _ = tokio::fs::remove_file(&final_path).await;
        return Err(AppError::Conflict(
            "upload session is no longer active".into(),
        ));
    }

    let hash = hasher.finalize();
    UploadSessionRepository::upsert_chunk(
        state.db.pool(),
        session.id,
        index,
        written as i64,
        &hash,
        now,
    )
    .await?;

    let received = UploadSessionRepository::list_chunks(state.db.pool(), session.id)
        .await?
        .len();

    Ok(Json(UploadChunkResponse {
        session_id: session.id,
        chunk_index: index,
        size: written as i64,
        blake3_hash: hash,
        received_chunks: received,
        total_chunks: session.total_chunks,
    }))
}

fn build_session_response(
    session: &UploadSession,
    chunks: &[crate::models::UploadChunk],
    file: Option<FileDto>,
    duplicate: Option<bool>,
) -> UploadSessionResponse {
    let received_chunks: Vec<u32> = chunks.iter().map(|c| c.chunk_index).collect();
    let received_bytes: i64 = chunks.iter().map(|c| c.size).sum();
    UploadSessionResponse {
        id: session.id,
        name: session.original_name.clone(),
        size: session.total_size,
        chunk_size: session.chunk_size,
        total_chunks: session.total_chunks,
        status: session.status.clone(),
        received_chunks,
        received_bytes,
        expires_at: session.expires_at,
        mime_type: session.mime_type.clone(),
        bucket_name: session.bucket_name.clone(),
        folder_id: session.folder_id,
        file,
        duplicate,
    }
}

/// `GET /api/files/uploads/:id` — report session state for resume.
pub async fn get_upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<UploadSessionResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    let session = find_owned_session(&state, &auth_user, id).await?;
    let chunks = UploadSessionRepository::list_chunks(state.db.pool(), session.id).await?;

    let mut file_dto = None;
    let mut duplicate = None;
    if session.is_completed() {
        if let Ok(done) = completed_response(&state, &session).await {
            duplicate = Some(done.duplicate);
            file_dto = Some(done.file);
        }
    }

    Ok(Json(build_session_response(
        &session,
        &chunks,
        file_dto,
        duplicate,
    )))
}

/// `POST /api/files/uploads/:id/complete` — assemble chunks and finalize.
pub async fn complete_upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    body: Body,
) -> AppResult<Json<UploadResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    // Bound the optional JSON body before reading so a large global request
    // limit (needed for single-request uploads) is never buffered here.
    let body = axum::body::to_bytes(body, MAX_COMPLETE_BODY_BYTES)
        .await
        .map_err(|_| AppError::BadRequest("request body too large".into()))?;
    let req: CompleteUploadRequest = if body.is_empty() {
        CompleteUploadRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::BadRequest(format!("invalid JSON body: {e}")))?
    };

    let session = find_owned_session(&state, &auth_user, id).await?;
    let now = Utc::now();
    if session.is_completed() {
        let done = completed_response(&state, &session).await?;
        return Ok(Json(done));
    }
    if session.is_expired(now) {
        return Err(AppError::Conflict("upload session expired".into()));
    }
    if !session.is_active() && !session.is_completing() {
        return Err(AppError::Conflict("upload session is not active".into()));
    }

    let mut effective_name = session.original_name.clone();
    if let Some(name) = req.name.as_deref() {
        let trimmed = name.trim().to_string();
        validate_component_name(&trimmed)
            .map_err(|e| AppError::BadRequest(format!("invalid file name: {e}")))?;
        effective_name = trimmed;
    }
    let mut effective_conflict = ConflictMode::parse(&session.conflict_mode);
    if let Some(raw) = req.on_conflict.as_deref() {
        effective_conflict = ConflictMode::parse(raw);
    }
    if req.overwrite {
        effective_conflict = ConflictMode::Overwrite;
    }

    // Atomically claim the session so concurrent complete requests cannot both
    // assemble and finalize the same upload.
    if !UploadSessionRepository::transition_status(
        state.db.pool(),
        session.id,
        UPLOAD_STATUS_ACTIVE,
        UPLOAD_STATUS_COMPLETING,
        now,
    )
    .await?
    {
        let latest = find_owned_session(&state, &auth_user, id).await?;
        if latest.is_completed() {
            let done = completed_response(&state, &latest).await?;
            return Ok(Json(done));
        }
        return Err(AppError::Conflict(
            "upload session is currently being completed".into(),
        ));
    }

    let dir = session_dir(&state, session.id);
    let assembled_path = dir.join(format!("assembled-{}.part", Uuid::new_v4()));
    let mut committed = false;

    let result: AppResult<UploadResponse> = async {
        let chunks = UploadSessionRepository::list_chunks(state.db.pool(), session.id).await?;
        let expected_total = session.total_chunks as usize;
        if chunks.len() != expected_total {
            return Err(AppError::BadRequest(format!(
                "upload incomplete: {} of {} chunks received",
                chunks.len(),
                expected_total
            )));
        }
        tokio::fs::create_dir_all(&dir).await.map_err(|e| {
            AppError::Storage(format!("failed to open upload staging directory: {e}"))
        })?;
        let mut out = tokio::fs::File::create(&assembled_path).await.map_err(|e| {
            AppError::Storage(format!("failed to create assembly file: {e}"))
        })?;
        let mut assembled: u64 = 0;
        let mut overall_hasher = Blake3Hasher::new();
        let mut buf = vec![0u8; ASSEMBLE_BUFFER_BYTES];

        for (expected_index, chunk) in chunks.iter().enumerate() {
            let chunk_index = chunk.chunk_index;
            if chunk_index as usize != expected_index {
                return Err(AppError::BadRequest(format!(
                    "upload missing chunk {expected_index}"
                )));
            }
            let expected_len = session.chunk_len(chunk_index).ok_or_else(|| {
                AppError::BadRequest(format!("chunk {chunk_index} out of range"))
            })?;
            if chunk.size < 0 || chunk.size as u64 != expected_len {
                return Err(AppError::BadRequest(format!(
                    "chunk {chunk_index} has unexpected recorded size"
                )));
            }
            let chunk_path = dir.join(chunk_file_name(chunk_index));
            let mut chunk_file = tokio::fs::File::open(&chunk_path).await.map_err(|e| {
                AppError::BadRequest(format!(
                    "chunk {chunk_index} is missing from staging: {e}"
                ))
            })?;
            let mut chunk_hasher = Blake3Hasher::new();
            let mut chunk_read: u64 = 0;
            loop {
                let n = chunk_file.read(&mut buf).await.map_err(|e| {
                    AppError::Storage(format!("failed to read chunk {chunk_index}: {e}"))
                })?;
                if n == 0 {
                    break;
                }
                chunk_read = chunk_read.saturating_add(n as u64);
                if chunk_read > expected_len {
                    return Err(AppError::BadRequest(format!(
                        "chunk {chunk_index} on disk exceeds expected size"
                    )));
                }
                chunk_hasher.update(&buf[..n]);
                overall_hasher.update(&buf[..n]);
                out.write_all(&buf[..n]).await.map_err(|e| {
                    AppError::Storage(format!("failed to assemble upload: {e}"))
                })?;
            }
            if chunk_read != expected_len {
                return Err(AppError::BadRequest(format!(
                    "chunk {chunk_index} on disk has {chunk_read} bytes, expected {expected_len}"
                )));
            }
            if chunk_hasher.finalize() != chunk.blake3_hash {
                return Err(AppError::BadRequest(format!(
                    "chunk {chunk_index} failed integrity check"
                )));
            }
            assembled = assembled.saturating_add(chunk_read);
        }
        out.flush().await.map_err(|e| {
            AppError::Storage(format!("failed to flush assembled upload: {e}"))
        })?;
        drop(out);

        let expected_size = u64::try_from(session.total_size).map_err(|_| {
            AppError::Internal("invalid upload session total_size".into())
        })?;
        if assembled != expected_size {
            return Err(AppError::BadRequest(format!(
                "assembled size {assembled} does not match declared size {expected_size}"
            )));
        }
        let hash = overall_hasher.finalize();

        let response = finalize_upload(
            &state,
            &auth_user,
            FinalizeUploadInput {
                staged_path: &assembled_path,
                hash,
                size: assembled,
                original_name: effective_name,
                mime_type: session.mime_type.clone(),
                bucket_name: session.bucket_name.clone(),
                folder_id: session.folder_id,
                conflict_mode: effective_conflict,
            },
        )
        .await?;
        committed = true;

        let completed_now = Utc::now();
        UploadSessionRepository::mark_completed(
            state.db.pool(),
            session.id,
            response.file.user_file_id,
            response.duplicate,
            completed_now,
            session_expiry(completed_now),
        )
        .await?;

        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(response)
    }
    .await;

    let _ = tokio::fs::remove_file(&assembled_path).await;
    if result.is_err() && !committed {
        // Keep the session resumable: release the completing claim so the
        // client can retry completion (e.g. after a 409 duplicate-name prompt)
        // without re-uploading any chunks.
        let _ = UploadSessionRepository::transition_status(
            state.db.pool(),
            session.id,
            UPLOAD_STATUS_COMPLETING,
            UPLOAD_STATUS_ACTIVE,
            Utc::now(),
        )
        .await;
    }
    result.map(Json)
}

/// `DELETE /api/files/uploads/:id` — cancel an upload session and remove its
/// staged chunks.
pub async fn cancel_upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    let session = find_owned_session(&state, &auth_user, id).await?;
    if session.is_completing() {
        return Err(AppError::Conflict(
            "upload session is currently being completed".into(),
        ));
    }
    UploadSessionRepository::delete(state.db.pool(), session.id).await?;
    let dir = session_dir(&state, session.id);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(Json(MessageResponse {
        message: "upload session cancelled".into(),
    }))
}
