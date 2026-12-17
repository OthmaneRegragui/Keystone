use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use crate::error::{AppError, AppResult};
use crate::models::{File, PreviewKind, PreviewStatus, SharedItemType, StorageObject, UserFile};
use crate::db::rows::{CreateStorageObjectData, FileRecord, FolderRecord, UserFileRecord};
use crate::db::repos::{
    buckets::AccessibleBucket, BotRepository, BucketRepository, FileRepository,
    FolderRepository, PreviewRepository, ShareRepository, StorageObjectRepository,
    UserFileRepository, UserRepository,
};
use crate::utils::hashing::blake3::{hash_bytes, Blake3Hasher};
use crate::utils::names::validate_component_name;
use serde::Deserialize;
use uuid::Uuid;

use crate::dto::*;
use crate::api::extractors::{AuthUser, BotCapability};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct ListFilesParams {
    pub page: Option<u32>,
    pub per_page: Option<u32>,
    pub search: Option<String>,
    pub bucket: Option<String>,
    pub folder_id: Option<String>,
}

// ── Request-hardening limits ──

/// Hard cap on the number of multipart fields accepted by `upload`.
const MAX_MULTIPART_FIELDS: usize = 16;
/// Hard cap for small text fields (bucket name, folder_id, overwrite flag).
const MAX_TEXT_FIELD_BYTES: usize = 4096;
/// Cap on the number of ids accepted by the batch endpoints.
const MAX_BATCH_IDS: usize = 500;
/// Cap on the free-text `search` parameter of list endpoints.
const MAX_SEARCH_LEN: usize = 256;

/// Read a multipart field in bounded chunks, rejecting anything larger than
/// `max_bytes` without ever buffering more than that much. This prevents a
/// client from exhausting server memory with a giant field *before* the
/// configured upload-size limit is applied.
async fn read_field_bytes(
    field: &mut axum::extract::multipart::Field<'_>,
    max_bytes: usize,
) -> AppResult<bytes::Bytes> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(AppError::BadRequest(format!(
                        "field exceeds maximum allowed size ({} bytes)",
                        max_bytes
                    )));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return Err(AppError::BadRequest(format!("failed to read field: {e}"))),
        }
    }
    Ok(bytes::Bytes::from(buf))
}

/// Read a small text field with a hard byte cap and UTF-8 validation.
async fn read_field_text(field: &mut axum::extract::multipart::Field<'_>) -> AppResult<String> {
    let data = read_field_bytes(field, MAX_TEXT_FIELD_BYTES).await?;
    String::from_utf8(data.to_vec())
        .map_err(|_| AppError::BadRequest("field is not valid UTF-8".into()))
}

/// Keep only header-safe, non-empty MIME strings (no CR/LF or other control
/// characters, capped length) so a stored value can never poison a response
/// header when the file is downloaded.
pub(crate) fn sanitize_mime_type(mime: String) -> Option<String> {
    let trimmed = mime.trim().to_string();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(trimmed)
}

/// MIME types that are safe to render inline. Stored files are attacker-
/// controlled, so anything that can execute active content (`text/html`,
/// `image/svg+xml`, `text/javascript`, XML, …) is excluded: serving those
/// inline in the application's origin would let a crafted file run scripts
/// there (stored XSS, amplified by the UI's `unsafe-inline` CSP). Everything
/// else is forced to `Content-Disposition: attachment` so the browser
/// downloads it instead of rendering it.
fn is_inline_safe(mime: &str) -> bool {
    let mime = mime.to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/avif"
            | "image/x-icon"
            | "video/mp4"
            | "video/webm"
            | "video/quicktime"
            | "video/x-matroska"
            | "video/x-msvideo"
            | "video/mpeg"
            | "video/x-ms-wmv"
            | "audio/mpeg"
            | "audio/wav"
            | "audio/ogg"
            | "audio/mp4"
            | "application/pdf"
            | "text/plain"
    )
}

/// Guess a MIME type from a filename extension. Used as a fallback when the
/// client does not provide a useful Content-Type on the multipart file part
/// (curl sends `application/octet-stream` for `-F`, and some tools send none).
/// Only covers common types so the frontend can classify/preview them.
fn guess_mime_type(filename: &str) -> Option<String> {
    let ext = filename.rsplit('.').next()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mpg" | "mpeg" => "video/mpeg",
        "wmv" => "video/x-ms-wmv",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "txt" | "md" | "log" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc" => "application/msword",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "ppt" => "application/vnd.ms-powerpoint",
        _ => return None,
    };
    Some(mime.to_string())
}

/// Resolve the MIME type to store for an uploaded file: use the client-provided
/// Content-Type unless it is missing or generic, then fall back to a filename
/// extension guess.
pub(crate) fn resolve_mime_type(client_mime: Option<String>, filename: Option<&str>) -> Option<String> {
    let generic = client_mime
        .as_deref()
        .map(|m| {
            m.eq_ignore_ascii_case("application/octet-stream")
                || m.eq_ignore_ascii_case("application/binary")
        })
        .unwrap_or(false);
    if !generic {
        return client_mime;
    }
    filename.and_then(guess_mime_type).or(client_mime)
}

/// Fetch the buckets accessible to a user, failing closed on DB errors.
pub(crate) async fn accessible_buckets(state: &AppState, user_id: Uuid) -> AppResult<Vec<AccessibleBucket>> {
    Ok(BucketRepository::list_accessible_to_user(
        state.db.pool(),
        &user_id.to_string(),
    )
    .await?)
}

fn can_upload_on(buckets: &[AccessibleBucket], name: &str) -> bool {
    buckets.iter().any(|b| b.name == name && b.can_upload)
}

fn can_download_on(buckets: &[AccessibleBucket], name: &str) -> bool {
    buckets.iter().any(|b| b.name == name && b.can_download)
}

/// Check a bucket's per-user storage limit (0 = unlimited). `bucket_used` is
/// the sum of active file sizes the user currently has in that bucket.
fn bucket_limit_allows(bucket: &AccessibleBucket, bucket_used: i64, additional: i64) -> bool {
    bucket.user_storage_limit <= 0
        || bucket_used.saturating_add(additional) <= bucket.user_storage_limit
}

/// Charge a bot's lifetime upload cap for a successful upload. Non-bot requests
/// pass through untouched.
async fn charge_bot_upload(state: &AppState, auth: &AuthUser, bytes: i64) -> AppResult<()> {
    if let Some(bot) = &auth.bot {
        if !BotRepository::charge_uploaded_bytes(state.db.pool(), bot.key_id, bytes).await? {
            return Err(AppError::Forbidden(format!(
                "bot '{}' upload limit reached",
                bot.name
            )));
        }
    }
    Ok(())
}

// ── Native-layout helpers ────────────────────────────────────
//
// A bucket can be configured to mirror the file manager on disk instead of
// storing content-addressed blobs. Every write below keeps that tree truthful:
// uploads, renames, moves and copies re-key the physical blob, and a move that
// crosses buckets materializes the blob in the destination bucket.

/// Read a file's bytes from whichever registered backend holds a copy.
async fn read_file_bytes(
    state: &AppState,
    file_id: Uuid,
    prefer_bucket: Option<&str>,
) -> AppResult<bytes::Bytes> {
    let objects = StorageObjectRepository::find_by_file_id(state.db.pool(), file_id).await?;
    let storage = state.storage.read().await;
    let registered = |so: &StorageObject| storage.get(&so.backend).is_some();
    let object = prefer_bucket
        .and_then(|bn| objects.iter().find(|so| so.backend == bn && registered(so)))
        .or_else(|| objects.iter().find(|so| registered(so)))
        .or_else(|| objects.first())
        .cloned()
        .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))?;
    let backend = storage
        .get(&object.backend)
        .ok_or_else(|| AppError::Internal("storage backend not found".into()))?;
    backend
        .get(&object.storage_path)
        .await
        .map_err(|e| AppError::Storage(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))
}

/// Best-effort removal of a blob plus its row that was created by the current
/// request but never linked to a user_file (quota races, early validation
/// failures). Without this a native row would linger at `ref_count = 1` and
/// block the path forever.
async fn discard_unlinked_blob(state: &AppState, file_id: Uuid) {
    if let Ok(objects) = StorageObjectRepository::find_by_file_id(state.db.pool(), file_id).await {
        let storage = state.storage.read().await;
        for obj in objects {
            if let Some(backend) = storage.get(&obj.backend) {
                let _ = backend.delete(&obj.storage_path).await;
            }
            let _ = StorageObjectRepository::delete(state.db.pool(), obj.id).await;
        }
    }
    let _ = FileRepository::delete(state.db.pool(), file_id).await;
}

/// Folder chain (root → leaf) names for a folder id.
async fn folder_chain_names(state: &AppState, folder_id: Option<Uuid>) -> AppResult<Vec<String>> {
    match folder_id {
        Some(fid) => Ok(FolderRepository::get_path(state.db.pool(), fid)
            .await?
            .into_iter()
            .map(|(_, name)| name)
            .collect()),
        None => Ok(Vec::new()),
    }
}

fn is_bucket_native(bucket: &crate::models::Bucket) -> bool {
    !bucket.uses_blake3()
}

/// Whether `bucket_name` uses the native (path-mirroring) layout.
async fn is_native_bucket(state: &AppState, bucket_name: &str) -> bool {
    BucketRepository::find_by_name(state.db.pool(), bucket_name)
        .await
        .ok()
        .flatten()
        .map(|bucket| is_bucket_native(&bucket))
        .unwrap_or(false)
}

/// Fully remove a native blob whose last reference is gone.
///
/// Native buckets mirror the file manager on disk, so a permanent delete must
/// take the file (and any folder the delete leaves empty) with it instead of
/// waiting for the GC, which never prunes directories. The storage object,
/// tombstone references and file row are dropped too, so the admin orphan view
/// does not report a physical file that no longer exists.
async fn purge_native_file(state: &AppState, file_id: Uuid) {
    let Ok(objects) = StorageObjectRepository::find_by_file_id(state.db.pool(), file_id).await
    else {
        return;
    };

    // Resolve backend handles up-front so no registry lock is held across I/O.
    let mut backends = Vec::with_capacity(objects.len());
    {
        let storage = state.storage.read().await;
        for obj in &objects {
            backends.push(storage.get(&obj.backend));
        }
    }

    for (obj, backend) in objects.iter().zip(backends.iter()) {
        // Safety net: never remove a path another live row still references.
        let shared = StorageObjectRepository::count_other_files_for_path(
            state.db.pool(),
            &obj.storage_path,
            file_id,
        )
        .await
        .unwrap_or(0);
        if shared == 0 {
            if let Some(backend) = backend {
                let _ = backend.delete(&obj.storage_path).await;
                let dir = parent_dir(&obj.storage_path);
                if !dir.is_empty() {
                    let _ = backend.remove_empty_dirs(dir).await;
                }
            }
        }
        let _ = StorageObjectRepository::delete(state.db.pool(), obj.id).await;
    }

    // A zero reference count means every remaining link is a tombstone, so the
    // rows go as well: nothing is left to attribute the deleted blob to.
    let _ = UserFileRepository::delete_by_file(state.db.pool(), file_id).await;
    let _ = FileRepository::delete(state.db.pool(), file_id).await;
}

/// Write `data` at the native key for `file_name` and create its own file row
/// and storage object. Fails if the path is already taken.
async fn store_native_file(
    state: &AppState,
    bucket_name: &str,
    username: &str,
    folder_id: Option<Uuid>,
    file_name: &str,
    data: bytes::Bytes,
    mime_type: Option<&str>,
) -> AppResult<File> {
    let folders = folder_chain_names(state, folder_id).await?;
    let key = crate::storage::layout::native_key(username, &folders, file_name)?;

    let backend = {
        let storage = state.storage.read().await;
        storage.get(bucket_name).ok_or_else(|| {
            AppError::Internal(format!("storage backend '{bucket_name}' not found"))
        })?
    };

    let taken =
        StorageObjectRepository::find_by_backend_and_path(state.db.pool(), bucket_name, &key)
            .await?
            .is_some()
            || backend
                .exists(&key)
                .await
                .map_err(|e| AppError::Storage(e.to_string()))?;
    if taken {
        return Err(AppError::FileAlreadyExists(format!(
            "a file named '{file_name}' already exists in this location"
        )));
    }

    backend
        .put(&key, data.clone())
        .await
        .map_err(|e| AppError::Storage(e.to_string()))?;

    let hash = hash_bytes(&data).await;
    let record = FileRecord::new_native(
        hash,
        file_name.to_string(),
        mime_type.map(|s| s.to_string()),
        data.len() as i64,
    );
    let file = FileRepository::create_native(state.db.pool(), record).await?;

    StorageObjectRepository::create(
        state.db.pool(),
        CreateStorageObjectData {
            file_id: file.id,
            backend: bucket_name.to_string(),
            storage_path: key,
        },
    )
    .await?;

    Ok(file)
}

/// Ensure `bucket_name` holds a content-addressed copy of `data`, returning the
/// file row to link to. The returned row always carries a reference for the
/// caller's new/updated link.
async fn store_dedup_file(
    state: &AppState,
    bucket_name: &str,
    data: &bytes::Bytes,
    mime_type: Option<&str>,
) -> AppResult<File> {
    let hash = hash_bytes(data).await;
    let (file, created) = crate::api::controllers::admin::imports::ensure_blob_in_backend(
        state,
        bucket_name,
        &hash,
        data,
        mime_type,
    )
    .await?;
    if !created {
        FileRepository::update_ref_count(state.db.pool(), file.id, 1).await?;
    }
    Ok(file)
}

/// Move a native blob from `from` to `to` on a bucket's backend. No-op when the
/// source is not physically present in this bucket.
async fn move_native_blob(
    state: &AppState,
    bucket_name: &str,
    from: &str,
    to: &str,
) -> AppResult<()> {
    if from == to {
        return Ok(());
    }
    let object =
        StorageObjectRepository::find_by_backend_and_path(state.db.pool(), bucket_name, from)
            .await?;
    let Some(object) = object else {
        return Ok(());
    };

    let backend = {
        let storage = state.storage.read().await;
        storage.get(bucket_name).ok_or_else(|| {
            AppError::Internal(format!("storage backend '{bucket_name}' not found"))
        })?
    };

    let taken = StorageObjectRepository::find_by_backend_and_path(state.db.pool(), bucket_name, to)
        .await?
        .is_some()
        || backend
            .exists(to)
            .await
            .map_err(|e| AppError::Storage(e.to_string()))?;
    if taken {
        return Err(AppError::FileAlreadyExists(
            "a file with that name already exists in this location".into(),
        ));
    }

    let data = backend
        .get(from)
        .await
        .map_err(|e| AppError::Storage(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))?;
    backend
        .put(to, data)
        .await
        .map_err(|e| AppError::Storage(e.to_string()))?;
    let _ = backend.delete(from).await;
    StorageObjectRepository::update_path(state.db.pool(), object.id, to).await?;
    Ok(())
}

/// Re-key every native blob below a folder when the folder itself is renamed or
/// moved. `old_chain` / `new_chain` are folder-name chains (root → leaf, below
/// the username) for the folder's old and new locations.
async fn rekey_native_subtree(
    state: &AppState,
    bucket_name: &str,
    username: &str,
    old_chain: &[String],
    new_chain: &[String],
) -> AppResult<()> {
    let old_prefix = crate::storage::layout::native_folder_prefix(username, old_chain)?;
    let new_prefix = crate::storage::layout::native_folder_prefix(username, new_chain)?;
    if old_prefix == new_prefix {
        return Ok(());
    }

    let objects = StorageObjectRepository::list_by_backend(state.db.pool(), bucket_name).await?;
    for object in objects {
        if !crate::storage::layout::is_under(&object.storage_path, &old_prefix) {
            continue;
        }
        let Some(to) =
            crate::storage::layout::rekey(&object.storage_path, &old_prefix, &new_prefix)
        else {
            continue;
        };
        move_native_blob(state, bucket_name, &object.storage_path, &to).await?;
    }
    Ok(())
}

/// Keep a native bucket's disk tree in sync after a user_file is renamed or
/// moved. Returns `Some(new_file)` when the link must be repointed at a freshly
/// materialized row (cross-bucket moves); `None` when the existing row is kept.
async fn sync_native_location(
    state: &AppState,
    user_file: &UserFile,
    username: &str,
    target_bucket: &str,
    target_folder: Option<Uuid>,
) -> AppResult<Option<File>> {
    let source_bucket = user_file.bucket_name.clone();
    let source_native = match source_bucket.as_deref() {
        Some(name) => BucketRepository::find_by_name(state.db.pool(), name)
            .await?
            .map(|b| is_bucket_native(&b))
            .unwrap_or(false),
        None => false,
    };
    let target = BucketRepository::find_by_name(state.db.pool(), target_bucket)
        .await?
        .ok_or_else(|| AppError::Internal(format!("bucket '{target_bucket}' not found")))?;
    let target_native = is_bucket_native(&target);

    // Nothing physical changes for a pure blake3→blake3 move.
    if !source_native && !target_native {
        return Ok(None);
    }

    if source_bucket.as_deref() == Some(target_bucket) {
        if !target_native {
            return Ok(None);
        }
        // Same native bucket: relocate the blob within the tree.
        let old_folders = folder_chain_names(state, user_file.folder_id).await?;
        let old_key =
            crate::storage::layout::native_key(username, &old_folders, &user_file.original_name)?;
        let new_folders = folder_chain_names(state, target_folder).await?;
        let new_key =
            crate::storage::layout::native_key(username, &new_folders, &user_file.original_name)?;
        move_native_blob(state, target_bucket, &old_key, &new_key).await?;
        return Ok(None);
    }

    // Cross-bucket: the destination needs its own physical copy, so the link is
    // repointed at a new file row. The old row's reference is released by the
    // caller and the GC removes its blob once it reaches zero.
    let data = read_file_bytes(state, user_file.file_id, source_bucket.as_deref()).await?;
    let file = if target_native {
        store_native_file(
            state,
            target_bucket,
            username,
            target_folder,
            &user_file.original_name,
            data,
            user_file.mime_type.as_deref(),
        )
        .await?
    } else {
        store_dedup_file(state, target_bucket, &data, user_file.mime_type.as_deref()).await?
    };
    Ok(Some(file))
}

/// Bot folder access check based on the folder's full path. The folder (and
/// every descendant) is reachable when the bot's path rules cover the path;
/// unrestricted bots always pass. Prefix matching replaces the old ancestor
/// walk — an allow rule on `/a` covers `/a/b/c`.
pub(crate) async fn require_bot_folder_access_ancestors(
    state: &AppState,
    auth: &AuthUser,
    folder: &crate::models::UserFolder,
) -> AppResult<()> {
    let Some(bot) = &auth.bot else {
        return Ok(());
    };
    let chain = FolderRepository::get_path(state.db.pool(), folder.id).await?;
    let rel = chain
        .iter()
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join("/");
    let path = format!("/{rel}");
    if !bot.path_allowed(&folder.bucket_name, &path) {
        return Err(AppError::Forbidden(format!(
            "bot '{}' cannot access folder '{}'",
            bot.name, folder.name
        )));
    }
    Ok(())
}

/// Bot access check against a single user-file. The file's full path (folder
/// path + original name, or `/name` at root) is evaluated against the bot's
/// path rules. Private files (no bucket) are always reachable, matching the
/// old allow-list behaviour.
async fn require_bot_file_access(
    state: &AppState,
    auth: &AuthUser,
    uf: &UserFile,
) -> AppResult<()> {
    let Some(bot) = &auth.bot else {
        return Ok(());
    };
    let Some(bucket) = uf.bucket_name.as_deref() else {
        return Ok(());
    };
    let path = match uf.folder_id {
        Some(fid) => {
            let chain = FolderRepository::get_path(state.db.pool(), fid).await?;
            let rel = chain
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join("/");
            format!("/{rel}/{}", uf.original_name)
        }
        None => format!("/{}", uf.original_name),
    };
    if !bot.path_allowed(bucket, &path) {
        return Err(AppError::Forbidden(format!(
            "bot '{}' cannot access this file",
            bot.name
        )));
    }
    Ok(())
}

/// What to do when an upload targets a path that already holds a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ConflictMode {
    /// Keep both: pick `<stem> (2)<ext>`, `<stem> (3)<ext>`, ... (API default).
    Rename,
    /// Fail with 409 FILE_ALREADY_EXISTS so the caller can prompt the user.
    Reject,
    /// Replace the existing file in place.
    Overwrite,
}

impl ConflictMode {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "reject" | "ask" => ConflictMode::Reject,
            "overwrite" | "replace" => ConflictMode::Overwrite,
            _ => ConflictMode::Rename,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConflictMode::Rename => "rename",
            ConflictMode::Reject => "reject",
            ConflictMode::Overwrite => "overwrite",
        }
    }
}

/// Split `name` into (stem, extension), treating a leading dot as part of the
/// stem so `.env` stays intact.
fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

/// `<stem> (n)<ext>`: the human-readable auto-rename shape.
fn suffixed_name(name: &str, n: u32) -> String {
    let (stem, ext) = split_name(name);
    format!("{stem} ({n}){ext}")
}

/// Pick the next name for a renamed upload that is free in this folder.
async fn next_upload_name(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    bucket_name: &str,
    folder_id: Option<Uuid>,
    requested: &str,
    counter: &mut u32,
) -> AppResult<String> {
    loop {
        if *counter > 10_000 {
            return Err(AppError::Internal(
                "could not generate a unique file name".into(),
            ));
        }
        let candidate = suffixed_name(requested, *counter);
        *counter += 1;
        if !UserFileRepository::name_taken_in_folder(
            pool,
            user_id,
            bucket_name,
            folder_id,
            &candidate,
        )
        .await?
        {
            return Ok(candidate);
        }
    }
}

/// A staged local file ready to be finalized into a stored user file.
pub(crate) struct FinalizeUploadInput<'a> {
    pub staged_path: &'a FsPath,
    pub hash: String,
    pub size: u64,
    pub original_name: String,
    pub mime_type: Option<String>,
    pub bucket_name: Option<String>,
    pub folder_id: Option<Uuid>,
    pub conflict_mode: ConflictMode,
}

/// Removes a staged temporary file when the request ends, unless disarmed.
struct StagedFileGuard {
    path: PathBuf,
    armed: bool,
}

impl StagedFileGuard {
    fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            armed: true,
        }
    }
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Stream a multipart field into a local file while hashing it. Enforces the
/// byte cap as chunks arrive so a large payload is never buffered in memory.
async fn stream_field_to_file(
    field: &mut axum::extract::multipart::Field<'_>,
    path: &FsPath,
    max_bytes: u64,
) -> AppResult<(u64, String)> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            AppError::Storage(format!("failed to create upload staging directory: {e}"))
        })?;
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| AppError::Storage(format!("failed to create staged upload: {e}")))?;
    let mut hasher = Blake3Hasher::new();
    let mut written: u64 = 0;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                written = written.saturating_add(chunk.len() as u64);
                if written > max_bytes {
                    drop(file);
                    let _ = tokio::fs::remove_file(path).await;
                    return Err(AppError::BadRequest(format!(
                        "field exceeds maximum allowed size ({} bytes)",
                        max_bytes
                    )));
                }
                hasher.update(&chunk);
                file.write_all(&chunk).await.map_err(|e| {
                    AppError::Storage(format!("failed to write staged upload: {e}"))
                })?;
            }
            Ok(None) => break,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(path).await;
                return Err(AppError::BadRequest(format!("failed to read field: {e}")));
            }
        }
    }
    file.flush()
        .await
        .map_err(|e| AppError::Storage(format!("failed to flush staged upload: {e}")))?;
    Ok((written, hasher.finalize()))
}

/// Resolve the target bucket and folder for an upload, enforcing bucket upload
/// permissions and the bot's bucket/folder allow-lists. Shared by the
/// single-request upload path and chunked-upload session creation.
pub(crate) struct ResolvedUploadTarget {
    pub backend_name: String,
    pub resolved_folder_id: Option<Uuid>,
}

pub(crate) async fn resolve_upload_target(
    state: &AppState,
    auth_user: &AuthUser,
    bucket_name: Option<&str>,
    folder_id: Option<Uuid>,
) -> AppResult<ResolvedUploadTarget> {
    // Resolve the target bucket. Fails closed (Forbidden) when the user has no
    // access or upload permission for it.
    let accessible = accessible_buckets(state, auth_user.user_id).await?;
    let backend_name = if let Some(bucket) = bucket_name {
        match accessible.iter().find(|b| b.name == bucket) {
            Some(b) if b.can_upload => bucket.to_string(),
            Some(_) => {
                return Err(AppError::Forbidden(format!(
                    "upload not permitted for bucket '{}'",
                    bucket
                )))
            }
            None => {
                return Err(AppError::Forbidden(format!(
                    "bucket '{}' not accessible",
                    bucket
                )))
            }
        }
    } else {
        // No bucket specified — use the user's first accessible bucket
        match accessible.iter().find(|b| b.can_upload) {
            Some(b) => b.name.clone(),
            None => {
                return Err(AppError::Forbidden(
                    "no accessible bucket with upload permission".into(),
                ))
            }
        }
    };

    // Bots must be restricted to their allowed buckets, even when no bucket was
    // explicitly requested (the default-pick above must respect the allow-list).
    auth_user.require_bot_bucket(&backend_name)?;

    // Validate folder_id before writing anything: the native layout derives the
    // on-disk path from the folder chain, so the folder must be resolved first.
    // It must belong to the user and to the bucket the file is actually being
    // stored in (backend_name).
    let resolved_folder_id = if let Some(uuid) = folder_id {
        let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, uuid)
            .await?
            .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
        if folder.bucket_name != backend_name {
            return Err(AppError::BadRequest(format!(
                "folder '{}' does not belong to bucket '{}'",
                folder.name, backend_name
            )));
        }
        require_bot_folder_access_ancestors(state, auth_user, &folder).await?;
        Some(uuid)
    } else {
        None
    };

    // A bot uploading to the bucket root must be able to access the root path.
    if resolved_folder_id.is_none() {
        if let Some(bot) = &auth_user.bot {
            if !bot.path_allowed(&backend_name, "") {
                return Err(AppError::Forbidden(format!(
                    "bot '{}' cannot upload to the root of bucket '{}'",
                    bot.name, backend_name
                )));
            }
        }
    }

    Ok(ResolvedUploadTarget {
        backend_name,
        resolved_folder_id,
    })
}

/// Finalize a staged upload into the bucket and create the user's file link.
///
/// Shared by the single-request `POST /api/files` path and chunked-upload
/// completion. The staged file is copied/streamed to the backend via
/// `put_from_path`, so the full payload is never loaded into memory here.
/// Content-addressed deduplication is applied for blake3 buckets:
/// - If the same content (blake3 hash) already exists on the backend, only a new
///   user_files entry is created (no duplicate blob stored).
/// - Each user gets their own original_name and mime_type for the same content.
pub(crate) async fn finalize_upload(
    state: &AppState,
    auth_user: &AuthUser,
    input: FinalizeUploadInput<'_>,
) -> AppResult<UploadResponse> {
    let FinalizeUploadInput {
        staged_path,
        hash,
        size,
        original_name,
        mime_type,
        bucket_name,
        folder_id,
        conflict_mode,
    } = input;

    let mut original_name = original_name.trim().to_string();
    validate_component_name(&original_name)
        .map_err(|e| AppError::BadRequest(format!("invalid file name: {e}")))?;

    if size == 0 {
        return Err(AppError::BadRequest("empty file".into()));
    }
    let size_i64 = i64::try_from(size)
        .map_err(|_| AppError::BadRequest("file exceeds maximum supported size".into()))?;

    let user = UserRepository::find_by_id(state.db.pool(), auth_user.user_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("user not found".into()))?;

    if !user.has_storage_available(size_i64) {
        return Err(AppError::BadRequest("storage quota exceeded".into()));
    }

    let target = resolve_upload_target(
        state,
        auth_user,
        bucket_name.as_deref(),
        folder_id,
    )
    .await?;
    let backend_name = target.backend_name;
    let resolved_folder_id = target.resolved_folder_id;

    let backend = {
        let storage = state.storage.read().await;
        storage.get(&backend_name).ok_or_else(|| {
            AppError::Internal(format!("storage backend '{}' not found", backend_name))
        })?
    };

    // The physical layout is a property of the bucket. Native buckets mirror the
    // file manager on disk and never deduplicate.
    let bucket = BucketRepository::find_by_name(state.db.pool(), &backend_name)
        .await?
        .ok_or_else(|| AppError::Internal(format!("bucket '{}' not found", backend_name)))?;
    let native_layout = !bucket.uses_blake3();

    // Folder chain (root → leaf) is needed to build the native storage key.
    let folder_names: Vec<String> = match resolved_folder_id {
        Some(fid) => FolderRepository::get_path(state.db.pool(), fid)
            .await?
            .into_iter()
            .map(|(_, name)| name)
            .collect(),
        None => Vec::new(),
    };

    // `existing_physical` is set only for a dedup hit (or a native overwrite of
    // a row whose link must be re-counted). It also gates the best-effort
    // cleanup below: an overwrite replaces a blob that already belonged to
    // another row and must never be removed if a later step of this request
    // fails.
    let mut existing_physical: Option<File> = None;
    let mut duplicate = false;

    let (file, storage_key) = if native_layout {
        // A native bucket stores at the human-readable path, so a name conflict
        // is a real disk collision. Resolve it per `on_conflict`: rename until a
        // free path is found, reject with 409, or replace the blob in place.
        let requested_name = original_name.clone();
        let mut rename_counter = 2u32;
        loop {
            let key = crate::storage::layout::native_key(
                &auth_user.username,
                &folder_names,
                &original_name,
            )?;
            let existing_obj = StorageObjectRepository::find_by_backend_and_path(
                state.db.pool(),
                &backend_name,
                &key,
            )
            .await?;

            // Resolve the object's owning row. A storage object without a `files`
            // row is an orphan left by an interrupted cleanup; drop the record and
            // treat the path as free.
            let existing_obj = match existing_obj {
                Some(obj) => match FileRepository::find_by_id(state.db.pool(), obj.file_id).await?
                {
                    Some(owner) => Some((obj, owner)),
                    None => {
                        let _ = StorageObjectRepository::delete(state.db.pool(), obj.id).await;
                        None
                    }
                },
                None => None,
            };

            match existing_obj {
                Some((obj, owner)) => {
                    // A soft-deleted file's row can linger until the GC runs. Its
                    // blob is still on disk, so treat a name whose owner has no live
                    // references like a free name rather than blocking the re-upload.
                    let stale = owner.ref_count <= 0;
                    if stale || conflict_mode == ConflictMode::Overwrite {
                        // Overwrite the blob in place and refresh its owning row.
                        backend
                            .put_from_path(&key, staged_path)
                            .await
                            .map_err(|e| AppError::Storage(e.to_string()))?;
                        FileRepository::update_content(
                            state.db.pool(),
                            obj.file_id,
                            &hash,
                            &original_name,
                            mime_type.as_deref(),
                            size_i64,
                        )
                        .await?;
                        let file = FileRepository::find_by_id(state.db.pool(), obj.file_id)
                            .await?
                            .ok_or_else(|| AppError::Internal("native file row vanished".into()))?;
                        duplicate = true;
                        // If the overwritten row's user link no longer exists, the
                        // new link created below must take a reference again.
                        existing_physical = Some(file.clone());
                        break (file, key);
                    }
                    if conflict_mode == ConflictMode::Reject {
                        return Err(AppError::FileAlreadyExists(format!(
                            "a file named '{original_name}' already exists in this location"
                        )));
                    }
                    // Rename: keep both, under the next free name.
                    original_name = next_upload_name(
                        state.db.pool(),
                        auth_user.user_id,
                        &backend_name,
                        resolved_folder_id,
                        &requested_name,
                        &mut rename_counter,
                    )
                    .await?;
                }
                None => {
                    // A directory left behind by an emptied folder can sit at this
                    // exact path; treat it as an occupied name.
                    let taken = backend
                        .exists(&key)
                        .await
                        .map_err(|e| AppError::Storage(e.to_string()))?;
                    if taken {
                        if conflict_mode != ConflictMode::Rename {
                            return Err(AppError::FileAlreadyExists(format!(
                                "a file named '{original_name}' already exists in this location"
                            )));
                        }
                        original_name = next_upload_name(
                            state.db.pool(),
                            auth_user.user_id,
                            &backend_name,
                            resolved_folder_id,
                            &requested_name,
                            &mut rename_counter,
                        )
                        .await?;
                        continue;
                    }
                    backend
                        .put_from_path(&key, staged_path)
                        .await
                        .map_err(|e| AppError::Storage(e.to_string()))?;

                    let record = FileRecord::new_native(
                        hash.clone(),
                        original_name.clone(),
                        mime_type.clone(),
                        size_i64,
                    );
                    let file = FileRepository::create_native(state.db.pool(), record).await?;

                    let storage_data = CreateStorageObjectData {
                        file_id: file.id,
                        backend: backend_name.clone(),
                        storage_path: key.clone(),
                    };
                    StorageObjectRepository::create(state.db.pool(), storage_data).await?;
                    break (file, key);
                }
            }
        }
    } else {
        // Check if a physical file with this hash already exists (deduplication).
        // NOTE: we do NOT increment ref_count here — that only happens after the
        // duplicate check below, when a new user_files entry will actually be
        // created (an overwrite must not bump the physical file's ref_count).
        existing_physical = FileRepository::find_by_hash(state.db.pool(), &hash).await?;
        duplicate = existing_physical.is_some();

        let key = crate::storage::layout::blake3_key(&hash)?;
        let file = if let Some(ref existing) = existing_physical {
            existing.clone()
        } else {
            // New (to us) content - store the blob and create the physical record.
            backend
                .put_from_path(&key, staged_path)
                .await
                .map_err(|e| AppError::Storage(e.to_string()))?;

            let record = FileRecord::new(
                hash.clone(),
                key.clone(),
                mime_type.clone(),
                size_i64,
            );
            let record_id = record.id;
            let file = FileRepository::create(state.db.pool(), record).await?;

            // If a concurrent upload created the same physical file first, our
            // insert was a no-op and this is effectively a dedup hit: account the
            // new reference exactly like the `existing_physical` branch below.
            if file.id != record_id {
                FileRepository::update_ref_count(state.db.pool(), file.id, 1).await?;
            }

            let storage_data = CreateStorageObjectData {
                file_id: file.id,
                backend: backend_name.clone(),
                storage_path: key.clone(),
            };
            StorageObjectRepository::create(state.db.pool(), storage_data).await?;
            file
        };
        (file, key)
    };

    // Pre-insert duplicate check: a user cannot have two ACTIVE user_files rows
    // for the same content+name in the SAME folder (the unique index
    // `idx_user_files_user_file` now includes the folder). The same content in
    // another folder is legitimate deduplication and uploads directly.
    if let Some(existing_uf) =
        UserFileRepository::find_active_in_folder_by_user_file_and_name(
            state.db.pool(),
            auth_user.user_id,
            file.id,
            &original_name,
            &backend_name,
            resolved_folder_id,
        )
        .await?
    {
        match conflict_mode {
            ConflictMode::Reject => {
                return Err(AppError::FileAlreadyExists(format!(
                    "a file named '{original_name}' already exists in this location"
                )));
            }
            ConflictMode::Rename => {
                let mut rename_counter = 2u32;
                original_name = next_upload_name(
                    state.db.pool(),
                    auth_user.user_id,
                    &backend_name,
                    resolved_folder_id,
                    &original_name,
                    &mut rename_counter,
                )
                .await?;
            }
            ConflictMode::Overwrite => {
                // Overwrite: keep the same row, just move it to the new bucket/folder.
                // No new user_files row, no storage_used bump, no ref_count bump.
                // If no bucket was specified, the row keeps its current bucket rather
                // than being cleared to NULL.
                let target_bucket = bucket_name.clone().or(existing_uf.bucket_name.clone());
                UserFileRepository::update_bucket_and_folder(
                    state.db.pool(),
                    existing_uf.id,
                    target_bucket,
                    resolved_folder_id,
                )
                .await?;
                if let Some(ref mime) = mime_type {
                    if existing_uf.mime_type.as_deref() != Some(mime.as_str()) {
                        UserFileRepository::update_mime_type(state.db.pool(), existing_uf.id, mime)
                            .await?;
                    }
                }
                let user_file = UserFileRepository::find_by_id(state.db.pool(), existing_uf.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Internal("user_file not found after update".to_string())
                    })?;

                charge_bot_upload(state, auth_user, size_i64).await?;

                return Ok(UploadResponse {
                    file: file_dto_from_user_file(&user_file, &file),
                    duplicate: true,
                });
            }
        }
    }

    // A new user_files reference will be created below (fresh row or restore of
    // a soft-deleted one), so enforce the bucket's per-user storage limit now.
    // `user_storage_limit` 0 means unlimited.
    let accessible = accessible_buckets(state, auth_user.user_id).await?;
    if let Some(acl) = accessible.iter().find(|b| b.name == backend_name) {
        let bucket_used = UserFileRepository::sum_active_size_by_user_and_bucket(
            state.db.pool(),
            auth_user.user_id,
            &backend_name,
        )
        .await?;
        if !bucket_limit_allows(acl, bucket_used, size_i64) {
            if existing_physical.is_none() {
                discard_unlinked_blob(state, file.id).await;
            }
            return Err(AppError::BadRequest(format!(
                "bucket '{}' storage limit exceeded (limit: {} bytes)",
                backend_name, acl.user_storage_limit
            )));
        }
    }

    // Charge quota atomically BEFORE creating user_files/ref_count so we don't
    // leave stored files uncharged on failure (prevents disk exhaustion).
    if !UserRepository::charge_storage(state.db.pool(), auth_user.user_id, size_i64).await? {
        if existing_physical.is_none() {
            discard_unlinked_blob(state, file.id).await;
        }
        return Err(AppError::BadRequest("storage quota exceeded".into()));
    }

    // A new user_files entry will be created below, so now the physical file's
    // ref_count may be incremented (dedup path).
    if let Some(ref existing) = existing_physical {
        if let Err(e) = FileRepository::update_ref_count(state.db.pool(), existing.id, 1).await {
            let _ =
                UserRepository::release_storage(state.db.pool(), auth_user.user_id, size_i64).await;
            return Err(e);
        }
    }

    // Create a user_files entry so this user has their own reference to the file.
    // Check for soft-deleted row with the same key first — restore it instead of inserting.
    let user_file_res = async {
        if let Some(deleted_uf) = UserFileRepository::find_deleted_in_folder_by_user_file_and_name(
            state.db.pool(),
            auth_user.user_id,
            file.id,
            &original_name,
            &backend_name,
            resolved_folder_id,
        ).await? {
            // Restore the soft-deleted entry. If no bucket was specified, keep the
            // row's previous bucket rather than clearing it to NULL.
            let restored_bucket = bucket_name.clone().or(deleted_uf.bucket_name.clone());
            UserFileRepository::restore(state.db.pool(), deleted_uf.id).await?;
            // Update bucket/folder if they changed
            if deleted_uf.bucket_name != restored_bucket || deleted_uf.folder_id != resolved_folder_id {
                UserFileRepository::update_bucket_and_folder(
                    state.db.pool(),
                    deleted_uf.id,
                    restored_bucket,
                    resolved_folder_id,
                ).await?;
            }
            // Refresh the MIME type if the client sent a more specific one.
            if let Some(ref mime) = mime_type {
                if deleted_uf.mime_type.as_deref() != Some(mime.as_str()) {
                    UserFileRepository::update_mime_type(state.db.pool(), deleted_uf.id, mime).await?;
                }
            }
            // Re-fetch to get updated data
            UserFileRepository::find_by_id(state.db.pool(), deleted_uf.id)
                .await?
                .ok_or_else(|| AppError::Internal("user_file not found after restore".to_string()))
        } else {
            // New row. Record the effective bucket (explicit or defaulted) so the
            // file is correctly attributed for access checks and bucket limits.
            let mut user_file_record = UserFileRecord::new(
                auth_user.user_id,
                file.id,
                original_name,
                mime_type.clone(),
                Some(backend_name),
            );
            user_file_record.folder_id = resolved_folder_id;
            UserFileRepository::create(state.db.pool(), user_file_record).await
        }
    }.await;

    let user_file = match user_file_res {
        Ok(uf) => uf,
        Err(e) => {
            let _ = UserRepository::release_storage(state.db.pool(), auth_user.user_id, size_i64)
                .await;
            if let Some(ref existing) = existing_physical {
                let _ = FileRepository::update_ref_count(state.db.pool(), existing.id, -1).await;
            }
            // Best-effort cleanup if we created a brand new physical file in this request
            if existing_physical.is_none() {
                let _ = backend.delete(&storage_key).await;
                // Try to remove storage objects for this file
                let sos = StorageObjectRepository::find_by_file_id(state.db.pool(), file.id).await.ok();
                if let Some(sos) = sos {
                    for so in sos {
                        let _ = StorageObjectRepository::delete(state.db.pool(), so.id).await;
                    }
                }
                let _ = FileRepository::delete(state.db.pool(), file.id).await;
            }
            return Err(e);
        }
    };

    if let Err(e) = charge_bot_upload(state, auth_user, size_i64).await {
        let _ = UserRepository::release_storage(state.db.pool(), auth_user.user_id, size_i64).await;
        if let Some(ref existing) = existing_physical {
            let _ = FileRepository::update_ref_count(state.db.pool(), existing.id, -1).await;
        } else {
            let _ = backend.delete(&storage_key).await;
            let sos = StorageObjectRepository::find_by_file_id(state.db.pool(), file.id).await.ok();
            if let Some(sos) = sos {
                for so in sos {
                    let _ = StorageObjectRepository::delete(state.db.pool(), so.id).await;
                }
            }
            let _ = FileRepository::delete(state.db.pool(), file.id).await;
        }
        let _ = UserFileRepository::delete(state.db.pool(), user_file.id).await;
        return Err(e);
    }

    Ok(UploadResponse {
        file: file_dto_from_user_file(&user_file, &file),
        duplicate,
    })
}

/// Upload a file in a single request. Small files use this endpoint; large
/// files should use the resumable chunked-upload endpoints under
/// `/api/files/uploads`. The multipart payload is streamed to a staging file
/// and then handed to [`finalize_upload`].
pub async fn upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    mut multipart: Multipart,
) -> AppResult<Json<UploadResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;

    // Enforce the effective upload size limit (admin setting, with config
    // fallback) while streaming the body — the file payload is never buffered
    // in memory, so a client cannot exhaust server memory before the limit is
    // applied.
    let max_bytes = state.upload_limits().await?.max_upload_size_bytes();

    let mut original_name: Option<String> = None;
    let mut mime_type: Option<String> = None;
    let mut staged_guard: Option<StagedFileGuard> = None;
    let mut staged_size: Option<u64> = None;
    let mut staged_hash: Option<String> = None;
    let mut bucket_name: Option<String> = None;
    let mut folder_id: Option<String> = None;
    let mut conflict_mode = ConflictMode::Rename;
    let mut overwrite_flag = false;
    let mut field_count = 0usize;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to read multipart: {e}")))?
    {
        field_count += 1;
        if field_count > MAX_MULTIPART_FIELDS {
            return Err(AppError::BadRequest(format!(
                "too many multipart fields (maximum {MAX_MULTIPART_FIELDS})"
            )));
        }

        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                if staged_guard.is_some() {
                    return Err(AppError::BadRequest(
                        "duplicate 'file' field in multipart upload".into(),
                    ));
                }
                original_name = field.file_name().map(|s| s.to_string());
                mime_type = resolve_mime_type(
                    field.content_type().and_then(|s| sanitize_mime_type(s.to_string())),
                    field.file_name(),
                );
                let staging_root = state.config.storage.upload_staging_root();
                let path = staging_root.join(format!("single-{}.part", Uuid::new_v4()));
                let guard = StagedFileGuard::new(&path);
                let (size, hash) = stream_field_to_file(&mut field, &path, max_bytes).await?;
                staged_guard = Some(guard);
                staged_size = Some(size);
                staged_hash = Some(hash);
            }
            "bucket" => {
                let val = read_field_text(&mut field).await?;
                if !val.is_empty() {
                    bucket_name = Some(val);
                }
            }
            "folder_id" => {
                let val = read_field_text(&mut field).await?;
                if !val.is_empty() {
                    folder_id = Some(val);
                }
            }
            "overwrite" => {
                let val = read_field_text(&mut field).await?;
                if val == "true" {
                    overwrite_flag = true;
                }
            }
            "on_conflict" => {
                // `rename` (default) keeps both files, `reject` returns 409 so
                // an interactive client can prompt, `overwrite` replaces.
                let val = read_field_text(&mut field).await?;
                conflict_mode = ConflictMode::parse(&val);
            }
            _ => {} // unknown fields are ignored for forward compatibility
        }
    }

    // The legacy boolean wins regardless of field order.
    if overwrite_flag {
        conflict_mode = ConflictMode::Overwrite;
    }

    let original_name = original_name
        .ok_or_else(|| AppError::BadRequest("missing filename".into()))?;
    let guard = staged_guard
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("no file data provided".into()))?;
    let size = staged_size.unwrap_or(0);
    if size == 0 {
        return Err(AppError::BadRequest("empty file".into()));
    }
    let folder_uuid = match folder_id.as_deref() {
        Some(fid) => Some(
            Uuid::parse_str(fid)
                .map_err(|_| AppError::BadRequest("invalid folder_id".into()))?,
        ),
        None => None,
    };

    let response = finalize_upload(
        &state,
        &auth_user,
        FinalizeUploadInput {
            staged_path: &guard.path,
            hash: staged_hash.unwrap_or_default(),
            size,
            original_name,
            mime_type,
            bucket_name,
            folder_id: folder_uuid,
            conflict_mode,
        },
    )
    .await?;

    Ok(Json(response))
}

/// List files owned by the current user (via user_files).
pub async fn list_files(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(params): Query<ListFilesParams>,
) -> AppResult<Json<FileListDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    if let Some(bucket) = params.bucket.as_deref() {
        auth_user.require_bot_bucket(bucket)?;
    }
    // Clamp pagination so `(page - 1) * per_page` can never overflow and the
    // query stays bounded.
    let page = params.page.unwrap_or(1).clamp(1, 1_000_000);
    let per_page = params.per_page.unwrap_or(20).clamp(1, 100);
    let offset = (page - 1) as i64 * per_page as i64;
    let limit = per_page as i64;

    // Cap free-text search to a sane length.
    let search_owned = params
        .search
        .as_deref()
        .unwrap_or("")
        .trim()
        .chars()
        .take(MAX_SEARCH_LEN)
        .collect::<String>();
    let search = if search_owned.is_empty() {
        None
    } else {
        Some(search_owned.as_str())
    };
    let bucket = params.bucket.as_deref();
    let folder_id = params
        .folder_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());
    let user_files_with_meta = UserFileRepository::list_by_user(
        state.db.pool(),
        auth_user.user_id,
        offset,
        limit,
        search,
        bucket,
        folder_id,
        auth_user.bot.as_ref(),
    )
    .await?;
    let total = UserFileRepository::count_by_user(
        state.db.pool(),
        auth_user.user_id,
        search,
        bucket,
        folder_id,
        auth_user.bot.as_ref(),
    )
    .await?;

    let files: Vec<FileDto> = user_files_with_meta
        .into_iter()
        .map(|(uf, blake3_hash, size, ref_count)| {
            // Synthesize a File-like metadata for the DTO
            let file = File {
                id: uf.file_id,
                blake3_hash,
                original_name: String::new(), // not used; we use uf.original_name
                mime_type: None,
                size,
                ref_count,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            file_dto_from_user_file(&uf, &file)
        })
        .collect();

    // Batch-check which files are shared
    let file_id_strs: Vec<String> = files.iter().map(|f| f.user_file_id.to_string()).collect();
    let shared_file_ids = ShareRepository::get_shared_file_ids(state.db.pool(), &file_id_strs).await.unwrap_or_default();
    let shared_set: std::collections::HashSet<String> = shared_file_ids.into_iter().collect();
    let mut files = files;
    for f in &mut files {
        f.is_shared = shared_set.contains(&f.user_file_id.to_string());
    }

    Ok(Json(FileListDto {
        files,
        total,
        page,
        per_page,
    }))
}

/// Report, for the current folder, whether each file (and each subfolder) has
/// reached the bucket's remote copy.
///
/// FTP-backed buckets keep a local staging copy and mirror to the server, so
/// "does it exist remotely" is the only truthful sync signal. All directories
/// are listed over a single FTP connection; a native bucket maps the folder
/// tree directly to remote paths, while content-addressed buckets only get
/// per-file states.
pub async fn sync_status(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(params): Query<ListFilesParams>,
) -> AppResult<Json<SyncStatusDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    let bucket_name = params
        .bucket
        .as_deref()
        .ok_or_else(|| AppError::BadRequest("bucket parameter is required".into()))?;
    auth_user.require_bot_bucket(bucket_name)?;

    let folder_id = params
        .folder_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());

    // A folder from another bucket would make the remote-path math wrong.
    if let Some(fid) = folder_id {
        let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, fid)
            .await?
            .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
        if folder.bucket_name != bucket_name {
            return Err(AppError::BadRequest(
                "folder is in a different bucket than requested".into(),
            ));
        }
    }

    let bucket = BucketRepository::find_by_name(state.db.pool(), bucket_name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket '{bucket_name}' not found")))?;

    let native = !bucket.uses_blake3();
    let checked_at = chrono::Utc::now();
    let disabled = |layout: &str| SyncStatusDto {
        enabled: false,
        layout: layout.to_string(),
        checked_at,
        files: std::collections::HashMap::new(),
        folders: std::collections::HashMap::new(),
        error: None,
    };

    let backend = {
        let storage = state.storage.read().await;
        match storage.get(&bucket.name) {
            Some(backend) => backend,
            None => return Ok(Json(disabled(&bucket.storage_layout))),
        }
    };

    let rows =
        StorageObjectRepository::list_folder_sync_rows(state.db.pool(), auth_user.user_id, bucket_name, folder_id)
            .await?;
    let subfolders =
        FolderRepository::list_children(state.db.pool(), auth_user.user_id, bucket_name, folder_id)
            .await?;

    // Where this folder lives on the remote copy (native layout only). Empty
    // folders have no file keys, so this is also what proves their existence.
    let current_dir = if native {
        let names = match folder_id {
            Some(id) => FolderRepository::get_path(state.db.pool(), id)
                .await?
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        };
        Some(crate::storage::layout::native_folder_prefix(
            &auth_user.username,
            &names,
        )?)
    } else {
        None
    };

    // Collect the remote directories to list. Native folders collapse to one
    // directory; content-addressed buckets spread over shard directories.
    let mut dirs: Vec<String> = Vec::new();
    let mut push_dir = |dir: &str| {
        if !dirs.iter().any(|d| d == dir) && dirs.len() < 64 {
            dirs.push(dir.to_string());
        }
    };
    if let Some(dir) = current_dir.as_deref() {
        push_dir(dir);
    }
    for row in &rows {
        push_dir(parent_dir(&row.storage_path));
    }

    let listings = match backend.remote_list_dirs(&dirs).await {
        Ok(Some(listings)) => listings,
        Ok(None) => return Ok(Json(disabled(&bucket.storage_layout))),
        Err(error) => {
            tracing::warn!(%error, bucket = %bucket.name, "failed to list remote sync state");
            return Ok(Json(SyncStatusDto {
                enabled: true,
                layout: bucket.storage_layout.clone(),
                checked_at,
                files: std::collections::HashMap::new(),
                folders: std::collections::HashMap::new(),
                error: Some(error.to_string()),
            }));
        }
    };

    let mut files = std::collections::HashMap::with_capacity(rows.len());
    for row in &rows {
        let dir = parent_dir(&row.storage_path);
        let name = row
            .storage_path
            .rsplit('/')
            .next()
            .unwrap_or(row.name.as_str());
        let remote = listings.get(dir).and_then(|entries| {
            entries
                .iter()
                .find(|entry| !entry.is_dir && entry.name == name)
        });
        let state = match remote {
            // A size mismatch means the remote copy is stale, not synced.
            Some(entry) if entry.size == Some(row.size.max(0) as u64) => "synced",
            _ => "pending",
        };
        files.insert(row.user_file_id.clone(), state.to_string());
    }

    let mut folders = std::collections::HashMap::with_capacity(subfolders.len());
    if native {
        if let Some(dir) = current_dir.as_deref() {
            let entries = listings.get(dir);
            for folder in &subfolders {
                let synced = entries.is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry.is_dir && entry.name == folder.name)
                });
                folders.insert(
                    folder.id.to_string(),
                    if synced { "synced" } else { "pending" }.to_string(),
                );
            }
        }
    }

    Ok(Json(SyncStatusDto {
        enabled: true,
        layout: bucket.storage_layout.clone(),
        checked_at,
        files,
        folders,
        error: None,
    }))
}

/// Directory portion of a backend-relative storage key (`""` when the key has
/// no separator, i.e. the backend root).
fn parent_dir(key: &str) -> &str {
    key.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

/// Re-upload one file from the bucket's local staging area to its remote FTP
/// server. Used by the "Push to FTP" button for files whose sync state is
/// `pending` (saved locally but missing or stale on the server).
pub async fn push_to_ftp(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;
    // id is the user_file id
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    let bucket_name = user_file
        .bucket_name
        .clone()
        .ok_or_else(|| AppError::BadRequest("file is not in a bucket".into()))?;
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &bucket_name) {
        return Err(AppError::Forbidden(format!(
            "upload not permitted for bucket '{bucket_name}'"
        )));
    }

    let objects = StorageObjectRepository::find_by_file_id(state.db.pool(), user_file.file_id).await?;
    let storage_path = objects
        .iter()
        .find(|object| object.backend == bucket_name)
        .map(|object| object.storage_path.clone())
        .ok_or_else(|| AppError::NotFound("no stored object for this bucket".into()))?;

    let backend = {
        let storage = state.storage.read().await;
        match storage.get(&bucket_name) {
            Some(backend) => backend,
            None => {
                return Err(AppError::BadRequest(format!(
                    "bucket '{bucket_name}' has no storage backend"
                )))
            }
        }
    };

    // Local-only buckets have no remote copy to push to.
    if backend.remote_list_dirs(&[]).await?.is_none() {
        return Err(AppError::BadRequest(format!(
            "bucket '{bucket_name}' has no remote FTP copy"
        )));
    }

    // `get` prefers the locally staged copy, so this reads from disk when the
    // file only exists locally; `put` rewrites the staged copy and mirrors it
    // to the FTP server, verifying the stored size.
    let data = backend.get(&storage_path).await?.ok_or_else(|| {
        AppError::NotFound(
            "the local staged copy is missing; the file cannot be re-uploaded".into(),
        )
    })?;
    let bytes = data.len();
    backend.put(&storage_path, data).await?;

    tracing::info!(
        user_file_id = %user_file.id,
        bucket = %bucket_name,
        key = %storage_path,
        bytes,
        "pushed locally staged file to the FTP server"
    );
    Ok(Json(MessageResponse {
        message: format!(
            "'{}' uploaded to the FTP server ({bytes} bytes)",
            user_file.original_name
        ),
    }))
}

/// Get a single file's metadata. Ensures the file belongs to the current user.
pub async fn get_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<FileDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    // id here is the user_file id
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("file data not found".into()))?;

    Ok(Json(file_dto_from_user_file(&user_file, &file)))
}

/// Download a file. Ensures the file belongs to the current user.
/// Load a user's file and serve its bytes with the requested Content-Disposition.
/// `attachment` forces the browser to download; `inline` lets it render the raw
/// bytes in place (images, videos, PDFs, …). Both require `files:read` and the
/// bucket's `can_download` permission.
async fn serve_file(
    state: &AppState,
    auth_user: &AuthUser,
    id: Uuid,
    disposition: &'static str,
    req_headers: &HeaderMap,
) -> Result<Response<Body>, AppError> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::Download)?;
    // id is the user_file id
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    // Check can_download permission for the bucket this file belongs to.
    // Files without a bucket are the user's private files and always allowed.
    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(state, auth_user.user_id).await?;
        if !can_download_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "download not permitted for bucket '{}'",
                bucket_name
            )));
        }
    }

    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("file data not found".into()))?;

    let storage_objects =
        StorageObjectRepository::find_by_file_id(state.db.pool(), file.id).await?;
    // Prefer the copy that lives in this file's own bucket, then any copy on a
    // currently-registered backend — buckets keep independent physical copies,
    // so a file may exist in several, and we must never serve from a backend
    // that no longer exists.
    let storage_obj = {
        let storage = state.storage.read().await;
        let registered = |so: &StorageObject| storage.get(&so.backend).is_some();
        user_file
            .bucket_name
            .as_deref()
            .and_then(|bn| {
                storage_objects
                    .iter()
                    .find(|so| so.backend == bn && registered(so))
            })
            .or_else(|| storage_objects.iter().find(|so| registered(so)))
            .or_else(|| storage_objects.first())
            .cloned()
    }
    .ok_or_else(|| AppError::NotFound("file not found in storage".into()))?;

    let backend = {
        let storage = state.storage.read().await;
        storage
            .get(&storage_obj.backend)
            .ok_or_else(|| AppError::Internal("storage backend not found".into()))?
    };

    let total_size = file.size.max(0) as u64;
    let parsed_range = parse_download_range(req_headers, total_size);
    let (status, content_range, data) = match parsed_range {
        DownloadRange::Unsatisfiable => return Ok(range_not_satisfiable(total_size)),
        DownloadRange::Partial(start, end) => {
            let data = backend
                .get_range(&storage_obj.storage_path, start, end + 1)
                .await
                .map_err(|e| AppError::Storage(e.to_string()))?
                .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))?;
            if data.is_empty() {
                return Ok(range_not_satisfiable(total_size));
            }
            let actual_end = start + data.len() as u64 - 1;
            (
                StatusCode::PARTIAL_CONTENT,
                Some(format!("bytes {start}-{actual_end}/{total_size}")),
                data,
            )
        }
        DownloadRange::Full => {
            let data = backend
                .get(&storage_obj.storage_path)
                .await
                .map_err(|e| AppError::Storage(e.to_string()))?
                .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))?;
            (StatusCode::OK, None, data)
        }
    };

    let content_type = user_file
        .mime_type
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Stored XSS defense: only serve content inline when its MIME type cannot
    // execute active content. Anything else (HTML, SVG, JS, XML, unknown) is
    // silently downgraded to `attachment` so the browser downloads it instead
    // of rendering it inside the application's origin.
    let disposition = if disposition == "inline" && !is_inline_safe(&content_type) {
        "attachment"
    } else {
        disposition
    };

    let mut headers = HeaderMap::new();
    // Stored MIME values are sanitized at upload time, but legacy rows may hold
    // anything — fall back to octet-stream instead of failing the download.
    headers.insert(
        "content-type",
        content_type
            .parse()
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    // ASCII-only, quote/backslash-free filename so the header can never be
    // poisoned with header injection and never fails to serialize.
    let safe_name: String = user_file
        .original_name
        .chars()
        .filter(|c| c.is_ascii() && !c.is_control() && *c != '"' && *c != '\\')
        .collect();
    let safe_name = if safe_name.is_empty() {
        "download".to_string()
    } else {
        safe_name
    };

    headers.insert(
        "content-disposition",
        format!("{disposition}; filename=\"{safe_name}\"")
            .parse()
            .map_err(|_| AppError::Internal("invalid content-disposition header".into()))?,
    );
    // Prevent MIME-sniffing attacks when serving a user-controlled content-type.
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("accept-ranges", HeaderValue::from_static("bytes"));
    headers.insert("content-length", data.len().into());
    if let Some(cr) = content_range {
        headers.insert(
            "content-range",
            cr.parse()
                .map_err(|_| AppError::Internal("invalid content-range header".into()))?,
        );
    }

    // Belt-and-braces for the raw endpoint: sandbox anything rendered inline so
    // even a browser MIME-confusion or a future inline-safe type regression
    // cannot execute scripts or open popups.
    if disposition == "inline" {
        headers.insert(
            "content-security-policy",
            HeaderValue::from_static("sandbox; default-src 'none'"),
        );
    }

    Ok((status, headers, data).into_response())
}

/// Parsed single-range `Range` request header.
pub(crate) enum DownloadRange {
    /// No (usable) range header: serve the whole object with `200 OK`.
    Full,
    /// Inclusive byte bounds, already clamped to the object size.
    Partial(u64, u64),
    /// Header was present but malformed or unsatisfiable: reply `416`.
    Unsatisfiable,
}

/// Parse a `Range: bytes=...` header for an object of `total` bytes.
///
/// Only a single range is supported. Unknown units are ignored per RFC 9110
/// (serve the full representation); malformed or out-of-bounds ranges produce
/// `Unsatisfiable` so the client gets a `416` with `Content-Range: bytes */N`.
pub(crate) fn parse_download_range(req_headers: &HeaderMap, total: u64) -> DownloadRange {
    let Some(raw) = req_headers.get("range").and_then(|v| v.to_str().ok()) else {
        return DownloadRange::Full;
    };
    let raw = raw.trim();
    let Some(spec) = raw.strip_prefix("bytes=") else {
        // Unsupported range unit: ignore the header.
        return DownloadRange::Full;
    };
    if spec.contains(',') {
        // Multi-range responses are not implemented; serving the full object
        // is an allowed response to a Range request.
        return DownloadRange::Full;
    }
    if total == 0 {
        return DownloadRange::Unsatisfiable;
    }
    let Some((start_s, end_s)) = spec.trim().split_once('-') else {
        return DownloadRange::Unsatisfiable;
    };
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // Suffix range: last N bytes.
        let Ok(suffix) = end_s.parse::<u64>() else {
            return DownloadRange::Unsatisfiable;
        };
        if suffix == 0 {
            return DownloadRange::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return DownloadRange::Partial(start, total - 1);
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return DownloadRange::Unsatisfiable;
    };
    if start >= total {
        return DownloadRange::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let Ok(end) = end_s.parse::<u64>() else {
            return DownloadRange::Unsatisfiable;
        };
        if end < start {
            return DownloadRange::Unsatisfiable;
        }
        end.min(total - 1)
    };
    DownloadRange::Partial(start, end)
}

pub(crate) fn range_not_satisfiable(total: u64) -> Response<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("accept-ranges", HeaderValue::from_static("bytes"));
    if let Ok(v) = format!("bytes */{total}").parse() {
        headers.insert("content-range", v);
    }
    (StatusCode::RANGE_NOT_SATISFIABLE, headers, "Range Not Satisfiable").into_response()
}

/// Download a file as an attachment (the browser saves it instead of rendering).
pub async fn download_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    req_headers: HeaderMap,
) -> Result<Response<Body>, AppError> {
    serve_file(&state, &auth_user, id, "attachment", &req_headers).await
}

/// Serve a file's raw bytes inline so the browser renders them (images, videos,
/// PDFs, …). This is the "raw content" endpoint: same bytes as download, but
/// with `Content-Disposition: inline` instead of `attachment`.
pub async fn raw_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    req_headers: HeaderMap,
) -> Result<Response<Body>, AppError> {
    serve_file(&state, &auth_user, id, "inline", &req_headers).await
}

/// Resolve a file for the read-only preview endpoints. Mirrors the read gate
/// in `serve_file`: `files:read`, download capability, bot path rules and the
/// bucket's `can_download` permission.
async fn load_previewable_file(
    state: &AppState,
    auth_user: &AuthUser,
    id: Uuid,
) -> AppResult<UserFile> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::Download)?;

    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(state, auth_user, &user_file).await?;

    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(state, auth_user.user_id).await?;
        if !can_download_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "download not permitted for bucket '{}'",
                bucket_name
            )));
        }
    }
    Ok(user_file)
}

/// Metadata for a file's background-generated preview. Text previews are
/// returned inline; thumbnail previews expose a `content_url` for
/// [`get_file_preview_content`].
pub async fn get_file_preview(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<FilePreviewDto>> {
    let user_file = load_previewable_file(&state, &auth_user, id).await?;
    let preview =
        PreviewRepository::find_by_file_id(state.db.pool(), user_file.file_id).await?;

    let dto = match preview {
        Some(p) if p.status == PreviewStatus::Ready => match p.kind {
            PreviewKind::Text => {
                let text = p.text().unwrap_or_default();
                FilePreviewDto {
                    status: "ready".to_string(),
                    kind: "text".to_string(),
                    mime_type: p.mime_type,
                    text: Some(text),
                    content_url: None,
                    error: None,
                }
            }
            PreviewKind::Thumbnail => FilePreviewDto {
                status: "ready".to_string(),
                kind: "thumbnail".to_string(),
                mime_type: p.mime_type,
                text: None,
                content_url: Some(format!("/api/files/{}/preview/content", user_file.id)),
                error: None,
            },
        },
        Some(p) => FilePreviewDto {
            status: p.status.as_str().to_string(),
            kind: p.kind.as_str().to_string(),
            mime_type: p.mime_type,
            text: None,
            content_url: None,
            error: p.error,
        },
        None => {
            // The worker has not reached this file yet; report the preview
            // kind it will produce so the UI knows what is coming.
            let kind = crate::utils::preview::classify(
                user_file.mime_type.as_deref(),
                &user_file.original_name,
            )
            .map(|target| target.kind().as_str())
            .unwrap_or("thumbnail");
            FilePreviewDto {
                status: "pending".to_string(),
                kind: kind.to_string(),
                mime_type: None,
                text: None,
                content_url: None,
                error: None,
            }
        }
    };

    Ok(Json(dto))
}

/// Serve the stored thumbnail/content bytes for a ready preview.
pub async fn get_file_preview_content(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Response<Body>, AppError> {
    let user_file = load_previewable_file(&state, &auth_user, id).await?;
    let preview = PreviewRepository::find_by_file_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("preview not available".into()))?;

    if preview.status != PreviewStatus::Ready {
        return Err(AppError::NotFound("preview not ready".into()));
    }
    let data = preview
        .content
        .ok_or_else(|| AppError::NotFound("preview has no content".into()))?;

    // Restrict the content type to the safe types the worker produces, so a
    // corrupted row can never turn into an active-content response.
    let content_type: &'static str = match preview.mime_type.as_deref() {
        Some("image/jpeg") => "image/jpeg",
        Some("image/png") => "image/png",
        Some("text/plain") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };

    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static(content_type));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    headers.insert(
        "cache-control",
        HeaderValue::from_static("private, max-age=300"),
    );
    headers.insert("content-length", data.len().into());

    Ok((StatusCode::OK, headers, axum::body::Bytes::from(data)).into_response())
}

/// Delete a file reference for the current user.
/// Removes the user_files entry and decrements the physical file's ref_count.
/// The physical blob is only cleaned up when no users reference it (ref_count <= 0).
pub async fn delete_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:delete")?;
    auth_user.require_bot_capability(BotCapability::Delete)?;
    // id is the user_file id
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    // Check can_upload permission for the bucket (delete requires write access)
    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(&state, auth_user.user_id).await?;
        if !can_upload_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "delete not permitted for bucket '{}'",
                bucket_name
            )));
        }
    }

    // Soft-delete: mark the file as deleted and release storage quota.
    // The file remains in the trash bin until the user permanently deletes it.
    UserFileRepository::delete(state.db.pool(), user_file.id).await?;

    // Remove any shares for this file so it no longer appears in recipients' shared views.
    let _ = ShareRepository::delete_by_item(state.db.pool(), SharedItemType::File, user_file.id).await;

    // Release the file's size from the user's storage quota so they can
    // re-upload immediately. Re-charging happens on restore.
    if let Ok(Some(file)) = FileRepository::find_by_id(state.db.pool(), user_file.file_id).await {
        let _ = UserRepository::release_storage(state.db.pool(), auth_user.user_id, file.size).await;
    }

    Ok(Json(MessageResponse {
        message: format!("file '{}' deleted", user_file.original_name),
    }))
}

/// Verify a file's integrity. Ensures the file belongs to the current user.
pub async fn verify_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<serde_json::Value>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::Download)?;
    // id is the user_file id
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    // Verifying reads the stored content, so it requires download permission
    // for the file's bucket (same gate as download_file).
    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(&state, auth_user.user_id).await?;
        if !can_download_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "download not permitted for bucket '{}'",
                bucket_name
            )));
        }
    }

    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("file data not found".into()))?;

    let storage_objects =
        StorageObjectRepository::find_by_file_id(state.db.pool(), file.id).await?;
    // Prefer the copy in this file's own bucket, then any registered backend.
    let storage_obj = {
        let storage = state.storage.read().await;
        let registered = |so: &StorageObject| storage.get(&so.backend).is_some();
        user_file
            .bucket_name
            .as_deref()
            .and_then(|bn| {
                storage_objects
                    .iter()
                    .find(|so| so.backend == bn && registered(so))
            })
            .or_else(|| storage_objects.iter().find(|so| registered(so)))
            .or_else(|| storage_objects.first())
            .cloned()
    }
    .ok_or_else(|| AppError::NotFound("file not found in storage".into()))?;

    let backend = {
        let storage = state.storage.read().await;
        storage
            .get(&storage_obj.backend)
            .ok_or_else(|| AppError::Internal("storage backend not found".into()))?
    };

    let data = backend
        .get(&storage_obj.storage_path)
        .await
        .map_err(|e| AppError::Storage(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("file data not found in storage".into()))?;

    let computed_hash = hash_bytes(&data).await;
    let valid = computed_hash == file.blake3_hash;

    Ok(Json(serde_json::json!({
        "file_id": file.id,
        "user_file_id": user_file.id,
        "expected_hash": file.blake3_hash,
        "computed_hash": computed_hash,
        "valid": valid,
    })))
}

/// List buckets visible to the current user, with merged permissions across groups.
pub async fn list_user_buckets(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> AppResult<Json<Vec<UserBucketDto>>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    let buckets =
        BucketRepository::list_accessible_to_user(state.db.pool(), &auth_user.user_id.to_string())
            .await?;

    // A bot only sees the buckets its rules allow it to operate in (a bucket
    // with no rules is always allowed).
    let buckets = match &auth_user.bot {
        Some(bot) => buckets
            .into_iter()
            .filter(|b| bot.bucket_allowed(&b.name))
            .collect(),
        None => buckets,
    };

    let remote_buckets: std::collections::HashSet<String> = {
        let storage = state.storage.read().await;
        buckets
            .iter()
            .filter(|b| {
                storage
                    .get(&b.name)
                    .is_some_and(|backend| backend.scheme() == "ftp")
            })
            .map(|b| b.name.clone())
            .collect()
    };

    let dtos: Vec<UserBucketDto> = buckets
        .into_iter()
        .map(|b| {
            let has_remote = remote_buckets.contains(&b.name);
            UserBucketDto {
                id: b.id,
                name: b.name,
                can_upload: b.can_upload,
                can_download: b.can_download,
                user_storage_limit: b.user_storage_limit,
                has_remote,
            }
        })
        .collect();

    Ok(Json(dtos))
}

// ── File rename / move ──

/// Rename a file (update its original_name).
pub async fn rename_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<RenameFileRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Edit)?;
    let name = body.name.trim().to_string();
    validate_component_name(&name)
        .map_err(|e| AppError::BadRequest(format!("invalid file name: {e}")))?;

    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    // Renaming is a write operation on the file's bucket.
    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(&state, auth_user.user_id).await?;
        if !can_upload_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "rename not permitted for bucket '{}'",
                bucket_name
            )));
        }
    }

    // Pre-check the unique index `idx_user_files_user_file
    // (user_id, file_id, original_name, bucket, folder)`: renaming to a name
    // that already exists for the same content in this folder (possible after
    // upload dedup) would otherwise surface as a raw 500.
    if UserFileRepository::find_active_in_folder_by_user_file_and_name(
        state.db.pool(),
        auth_user.user_id,
        user_file.file_id,
        &name,
        user_file.bucket_name.as_deref().unwrap_or_default(),
        user_file.folder_id,
    )
    .await?
    .is_some()
    {
        return Err(AppError::FileAlreadyExists(format!(
            "a file named '{name}' already exists in this location"
        )));
    }

    // Native buckets mirror the file manager on disk, so rename the blob too.
    if let Some(ref bucket_name) = user_file.bucket_name {
        if let Some(bucket) = BucketRepository::find_by_name(state.db.pool(), bucket_name).await? {
            if is_bucket_native(&bucket) {
                let folders = folder_chain_names(&state, user_file.folder_id).await?;
                let old_key = crate::storage::layout::native_key(
                    &auth_user.username,
                    &folders,
                    &user_file.original_name,
                )?;
                let new_key =
                    crate::storage::layout::native_key(&auth_user.username, &folders, &name)?;
                move_native_blob(&state, bucket_name, &old_key, &new_key).await?;
            }
        }
    }

    UserFileRepository::update_name(state.db.pool(), user_file.id, &name).await?;

    Ok(Json(MessageResponse {
        message: format!("file renamed to '{name}'"),
    }))
}

/// Move a file to a different folder/bucket (or root if folder_id is null).
/// Supports cross-bucket moves. When no target bucket is given, a target folder
/// determines the bucket (folders always belong to exactly one bucket), so a
/// file can never end up "inside" a folder of a different bucket.
pub async fn move_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<MoveFileRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Edit)?;
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    let mut target_bucket = body.bucket_name.clone().or(user_file.bucket_name.clone());

    // Validate the target folder belongs to the user and resolve the effective
    // target bucket: an explicit bucket must match the folder's bucket, and a
    // missing bucket adopts the folder's bucket.
    if let Some(target_folder_id) = body.folder_id {
        let target_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            target_folder_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("target folder not found".into()))?;

        require_bot_folder_access_ancestors(&state, &auth_user, &target_folder).await?;

        match &target_bucket {
            Some(b) if b != &target_folder.bucket_name => {
                return Err(AppError::BadRequest(
                    "target folder is in a different bucket than specified".into(),
                ));
            }
            Some(_) => {}
            None => target_bucket = Some(target_folder.bucket_name.clone()),
        }
    }

    // Moving a file (re-parenting or re-bucketing) mutates the user's file
    // tree in the target location, so upload permission on the *target* bucket
    // is required regardless of whether it differs from the source bucket. A
    // download-only user must not be able to reorganise a read-only bucket.
    if let Some(ref tb) = target_bucket {
        auth_user.require_bot_bucket(tb)?;
        let accessible = accessible_buckets(&state, auth_user.user_id).await?;
        if !can_upload_on(&accessible, tb) {
            return Err(AppError::Forbidden(format!(
                "upload not permitted for bucket '{}'",
                tb
            )));
        }
    }

    // A bot moving a file to the bucket root must be allowed to access the
    // root path (mirrors the upload/create-folder root gates).
    if body.folder_id.is_none() {
        if let Some(bot) = &auth_user.bot {
            if let Some(ref tb) = target_bucket {
                if !bot.path_allowed(tb, "") {
                    return Err(AppError::Forbidden(format!(
                        "bot '{}' cannot move files to the root of bucket '{}'",
                        bot.name, tb
                    )));
                }
            }
        }
    }

    let effective_target = target_bucket
        .clone()
        .or_else(|| user_file.bucket_name.clone());
    let repointed = match effective_target.as_deref() {
        Some(target) => {
            sync_native_location(
                &state,
                &user_file,
                &auth_user.username,
                target,
                body.folder_id,
            )
            .await?
        }
        None => None,
    };

    match repointed {
        Some(ref new_file) => {
            UserFileRepository::update_bucket_folder_and_file(
                state.db.pool(),
                user_file.id,
                target_bucket.clone(),
                body.folder_id,
                new_file.id,
            )
            .await?;
            // The old row lost this link; the GC removes its blob once the last
            // reference is gone.
            let _ = FileRepository::update_ref_count(state.db.pool(), user_file.file_id, -1).await;
        }
        None => {
            UserFileRepository::update_bucket_and_folder(
                state.db.pool(),
                user_file.id,
                target_bucket,
                body.folder_id,
            )
            .await?;
        }
    }

    // Folder shares materialise a per-file row when the folder is shared, so a
    // file moved out of a shared folder would otherwise keep the recipient's
    // access. Revoke the file's shares; a file that stays inside a shared folder
    // keeps working access via the ancestor-folder check in
    // `sharing::download_shared_file`.
    let _ = ShareRepository::delete_by_user_file_ids(state.db.pool(), &[user_file.id.to_string()])
        .await;

    Ok(Json(MessageResponse {
        message: "file moved".into(),
    }))
}

/// Pick a copy name ("<base> - Copy", "<base> - Copy (2)", ...) that does not
/// collide with an existing ACTIVE or soft-deleted user_files row for the same
/// user + file. Soft-deleted rows still occupy the unique index
/// `idx_user_files_user_file (user_id, file_id, original_name)`, so a naive
/// "X - Copy" would collide after a delete-then-recopy.
async fn available_copy_name(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    file_id: Uuid,
    base: &str,
) -> AppResult<String> {
    let mut name = format!("{base} - Copy");
    let mut n = 2u32;
    loop {
        let active =
            UserFileRepository::find_active_by_user_file_and_name(pool, user_id, file_id, &name)
                .await?;
        let deleted =
            UserFileRepository::find_deleted_by_user_file_and_name(pool, user_id, file_id, &name)
                .await?;
        if active.is_none() && deleted.is_none() {
            return Ok(name);
        }
        name = format!("{base} - Copy ({n})");
        n += 1;
        if n > 1000 {
            return Err(AppError::Internal(
                "could not generate a unique copy name".into(),
            ));
        }
    }
}

/// Resolve the name for a copy of `source` and, when the target bucket uses the
/// native layout, materialize a physical copy at that name. Returns
/// `(copy_name, file_id_to_link, materialized)`.
async fn prepare_copy(
    state: &AppState,
    username: &str,
    source: &UserFile,
    target_bucket: &str,
    target_folder: Option<Uuid>,
) -> AppResult<(String, Uuid, bool)> {
    let mut copy_name = available_copy_name(
        state.db.pool(),
        source.user_id,
        source.file_id,
        &source.original_name,
    )
    .await?;
    validate_component_name(&copy_name).map_err(|e| {
        AppError::BadRequest(format!("cannot copy: the copy name would be invalid: {e}"))
    })?;

    let target = BucketRepository::find_by_name(state.db.pool(), target_bucket)
        .await?
        .ok_or_else(|| AppError::Internal(format!("bucket '{target_bucket}' not found")))?;
    if !is_bucket_native(&target) {
        return Ok((copy_name, source.file_id, false));
    }

    // Every native copy is its own physical file, so pick a name free on disk.
    let folders = folder_chain_names(state, target_folder).await?;
    let backend = {
        let storage = state.storage.read().await;
        storage.get(target_bucket).ok_or_else(|| {
            AppError::Internal(format!("storage backend '{target_bucket}' not found"))
        })?
    };
    let mut n = 2u32;
    loop {
        let key = crate::storage::layout::native_key(username, &folders, &copy_name)?;
        let taken =
            StorageObjectRepository::find_by_backend_and_path(state.db.pool(), target_bucket, &key)
                .await?
                .is_some()
                || backend
                    .exists(&key)
                    .await
                    .map_err(|e| AppError::Storage(e.to_string()))?;
        if !taken {
            break;
        }
        copy_name = format!("{} - Copy ({n})", source.original_name);
        n += 1;
        if n > 1000 {
            return Err(AppError::Internal(
                "could not generate a unique copy name".into(),
            ));
        }
    }

    let data = read_file_bytes(state, source.file_id, source.bucket_name.as_deref()).await?;
    let file = store_native_file(
        state,
        target_bucket,
        username,
        target_folder,
        &copy_name,
        data,
        source.mime_type.as_deref(),
    )
    .await?;
    Ok((copy_name, file.id, true))
}

/// Best-effort removal of a newly materialized file whose link could not be
/// created (quota race, unique violation, …).
async fn discard_materialized_file(state: &AppState, file_id: Uuid) {
    if let Ok(objects) = StorageObjectRepository::find_by_file_id(state.db.pool(), file_id).await {
        let storage = state.storage.read().await;
        for obj in objects {
            if let Some(backend) = storage.get(&obj.backend) {
                let _ = backend.delete(&obj.storage_path).await;
            }
            let _ = StorageObjectRepository::delete(state.db.pool(), obj.id).await;
        }
    }
    let _ = FileRepository::delete(state.db.pool(), file_id).await;
}

/// Copy a file to a different folder/bucket. Creates a new user_files entry
/// pointing to the same physical file (content-addressed dedup).
pub async fn copy_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<CopyFileRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Copy)?;
    let user_file = UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found".into()))?;

    require_bot_file_access(&state, &auth_user, &user_file).await?;

    // Resolve the effective target bucket: an explicit bucket must match the
    // folder's bucket, and a missing bucket adopts the folder's bucket.
    let mut target_bucket = body.bucket_name.clone();
    if let Some(target_folder_id) = body.folder_id {
        let target_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            target_folder_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("target folder not found".into()))?;

        require_bot_folder_access_ancestors(&state, &auth_user, &target_folder).await?;

        match &target_bucket {
            Some(b) if b != &target_folder.bucket_name => {
                return Err(AppError::BadRequest(
                    "target folder is in a different bucket than specified".into(),
                ));
            }
            Some(_) => {}
            None => target_bucket = Some(target_folder.bucket_name.clone()),
        }
    }
    let target_bucket =
        target_bucket.unwrap_or_else(|| user_file.bucket_name.clone().unwrap_or_default());

    auth_user.require_bot_bucket(&target_bucket)?;

    // A bot copying a file to the bucket root must be allowed to access the
    // root path (mirrors the upload/create-folder root gates).
    if body.folder_id.is_none() {
        if let Some(bot) = &auth_user.bot {
            if !bot.path_allowed(&target_bucket, "") {
                return Err(AppError::Forbidden(format!(
                    "bot '{}' cannot copy files to the root of bucket '{}'",
                    bot.name, target_bucket
                )));
            }
        }
    }

    let accessible = accessible_buckets(&state, auth_user.user_id).await?;

    // Copying out of a bucket requires download permission on the SOURCE bucket.
    // Otherwise a user who can only upload to (but not download from) a bucket
    // could copy its files into a writable bucket and read them there.
    if let Some(ref source_bucket) = user_file.bucket_name {
        if !can_download_on(&accessible, source_bucket) {
            return Err(AppError::Forbidden(format!(
                "download not permitted for bucket '{}'",
                source_bucket
            )));
        }
    }

    // Copying requires upload permission on the target bucket.
    if !can_upload_on(&accessible, &target_bucket) {
        return Err(AppError::Forbidden(format!(
            "upload not permitted for bucket '{}'",
            target_bucket
        )));
    }

    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::NotFound("file data not found".into()))?;

    // Enforce the bucket's per-user storage limit before creating the copy
    // (each copy is a new logical reference charged against the user's quota).
    if let Some(acl) = accessible.iter().find(|b| b.name == target_bucket) {
        let bucket_used = UserFileRepository::sum_active_size_by_user_and_bucket(
            state.db.pool(),
            auth_user.user_id,
            &target_bucket,
        )
        .await?;
        if !bucket_limit_allows(acl, bucket_used, file.size) {
            return Err(AppError::BadRequest(format!(
                "bucket '{}' storage limit exceeded (limit: {} bytes)",
                target_bucket, acl.user_storage_limit
            )));
        }
    }

    let (copy_name, copy_file_id, materialized_copy) = prepare_copy(
        &state,
        &auth_user.username,
        &user_file,
        &target_bucket,
        body.folder_id,
    )
    .await?;

    let mut record = UserFileRecord::new(
        auth_user.user_id,
        copy_file_id,
        copy_name,
        user_file.mime_type.clone(),
        Some(target_bucket.clone()),
    );
    record.folder_id = body.folder_id;

    // Charge quota atomically BEFORE creating the reference, compensating on
    // failure, so a concurrent copy can never push the user over the limit.
    if !UserRepository::charge_storage(state.db.pool(), auth_user.user_id, file.size).await? {
        if materialized_copy {
            discard_materialized_file(&state, copy_file_id).await;
        }
        return Err(AppError::BadRequest("storage quota exceeded".into()));
    }
    match UserFileRepository::create(state.db.pool(), record).await {
        Ok(_) => {
            // A new logical reference exists: keep ref_count consistent with the
            // upload dedup path, where every new user_files row counts toward the
            // physical file. A materialized native copy already starts at 1.
            if !materialized_copy {
                FileRepository::update_ref_count(state.db.pool(), user_file.file_id, 1).await?;
            }
        }
        Err(e) => {
            let _ = UserRepository::release_storage(state.db.pool(), auth_user.user_id, file.size)
                .await;
            if materialized_copy {
                discard_materialized_file(&state, copy_file_id).await;
            }
            return Err(e);
        }
    }

    Ok(Json(MessageResponse {
        message: "file copied".into(),
    }))
}

/// Batch move multiple files to a different folder/bucket.
pub async fn batch_move(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(body): Json<BatchMoveRequest>,
) -> AppResult<Json<BatchResultResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Edit)?;
    if body.file_ids.is_empty() {
        return Err(AppError::BadRequest("file_ids cannot be empty".into()));
    }
    if body.file_ids.len() > MAX_BATCH_IDS {
        return Err(AppError::BadRequest(format!(
            "too many file ids (maximum {MAX_BATCH_IDS})"
        )));
    }

    let accessible = accessible_buckets(&state, auth_user.user_id).await?;

    // Validate the target folder up-front and derive its bucket (folders always
    // belong to exactly one bucket).
    let target_folder_bucket: Option<String> = if let Some(target_folder_id) = body.folder_id {
        let target_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            target_folder_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("target folder not found".into()))?;

        require_bot_folder_access_ancestors(&state, &auth_user, &target_folder).await?;

        if let Some(ref b) = body.bucket_name {
            if b != &target_folder.bucket_name {
                return Err(AppError::BadRequest(
                    "target folder is in a different bucket than specified".into(),
                ));
            }
        }
        Some(target_folder.bucket_name)
    } else {
        None
    };

    let mut success = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();

    for file_id in &body.file_ids {
        match UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, *file_id).await {
            Ok(Some(uf)) => {
                // A bot may only move files it is allowed to access.
                if require_bot_file_access(&state, &auth_user, &uf).await.is_err() {
                    failed += 1;
                    errors.push(format!("{}: no permission", uf.original_name));
                    continue;
                }
                // Effective target bucket: explicit bucket, else the folder's
                // bucket, else the file's current bucket.
                let bucket = body
                    .bucket_name
                    .clone()
                    .or_else(|| target_folder_bucket.clone())
                    .or(uf.bucket_name.clone());

                // A move always mutates the target bucket's file tree, so
                // upload permission on the *effective* target is required even
                // for a same-bucket re-parent. An empty bucket name would also
                // skip real ACL checks and orphan the row, so reject it.
                let Some(target) = bucket.as_deref() else {
                    failed += 1;
                    errors.push(format!("{}: no target bucket", uf.original_name));
                    continue;
                };
                if target.is_empty() {
                    failed += 1;
                    errors.push(format!("{}: invalid empty target bucket", uf.original_name));
                    continue;
                }
                if auth_user.require_bot_bucket(target).is_err() {
                    failed += 1;
                    errors.push(format!(
                        "{}: no permission for bucket '{}'",
                        uf.original_name, target
                    ));
                    continue;
                }
                if !can_upload_on(&accessible, target) {
                    failed += 1;
                    errors.push(format!(
                        "{}: no upload permission for bucket '{}'",
                        uf.original_name, target
                    ));
                    continue;
                }

                // A bot moving a file to the bucket root must be allowed to
                // access the root path.
                if body.folder_id.is_none() {
                    if let Some(bot) = &auth_user.bot {
                        if !bot.path_allowed(target, "") {
                            failed += 1;
                            errors.push(format!(
                                "{}: bot cannot move to the root of bucket '{}'",
                                uf.original_name, target
                            ));
                            continue;
                        }
                    }
                }

                let repointed = match sync_native_location(
                    &state,
                    &uf,
                    &auth_user.username,
                    target,
                    body.folder_id,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        failed += 1;
                        errors.push(format!("{}: {}", uf.original_name, e));
                        continue;
                    }
                };

                let updated = match repointed {
                    Some(ref new_file) => {
                        let res = UserFileRepository::update_bucket_folder_and_file(
                            state.db.pool(),
                            uf.id,
                            Some(target.to_string()),
                            body.folder_id,
                            new_file.id,
                        )
                        .await;
                        if matches!(res, Ok(true)) {
                            let _ =
                                FileRepository::update_ref_count(state.db.pool(), uf.file_id, -1)
                                    .await;
                        }
                        res
                    }
                    None => {
                        UserFileRepository::update_bucket_and_folder(
                            state.db.pool(),
                            uf.id,
                            Some(target.to_string()),
                            body.folder_id,
                        )
                        .await
                    }
                };

                match updated {
                    Ok(true) => {
                        // See `move_file`: drop materialised shares so a file
                        // moved out of a shared folder loses the recipient's
                        // access (ancestor checks preserve legitimate access).
                        let _ = ShareRepository::delete_by_user_file_ids(
                            state.db.pool(),
                            &[uf.id.to_string()],
                        )
                        .await;
                        success += 1
                    }
                    Ok(false) => { failed += 1; errors.push(format!("{}: not found", uf.original_name)); }
                    Err(e) => { failed += 1; errors.push(format!("{}: {}", uf.original_name, e)); }
                }
            }
            _ => { failed += 1; errors.push(format!("file {} not found", file_id)); }
        }
    }

    Ok(Json(BatchResultResponse {
        success,
        failed,
        errors,
    }))
}

/// Batch copy multiple files to a different folder/bucket.
pub async fn batch_copy(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(body): Json<BatchCopyRequest>,
) -> AppResult<Json<BatchResultResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Copy)?;
    if body.file_ids.is_empty() {
        return Err(AppError::BadRequest("file_ids cannot be empty".into()));
    }
    if body.file_ids.len() > MAX_BATCH_IDS {
        return Err(AppError::BadRequest(format!(
            "too many file ids (maximum {MAX_BATCH_IDS})"
        )));
    }

    let accessible = accessible_buckets(&state, auth_user.user_id).await?;

    // Validate the target folder up-front and derive its bucket.
    let target_folder_bucket: Option<String> = if let Some(target_folder_id) = body.folder_id {
        let target_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            target_folder_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("target folder not found".into()))?;

        require_bot_folder_access_ancestors(&state, &auth_user, &target_folder).await?;

        if let Some(ref b) = body.bucket_name {
            if b != &target_folder.bucket_name {
                return Err(AppError::BadRequest(
                    "target folder is in a different bucket than specified".into(),
                ));
            }
        }
        Some(target_folder.bucket_name)
    } else {
        None
    };

    let mut success = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();

    for file_id in &body.file_ids {
        match UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, *file_id).await {
            Ok(Some(uf)) => {
                // A bot may only copy files it is allowed to access.
                if require_bot_file_access(&state, &auth_user, &uf).await.is_err() {
                    failed += 1;
                    errors.push(format!("{}: no permission", uf.original_name));
                    continue;
                }
                // Effective target bucket: explicit bucket, else the folder's
                // bucket, else the file's current bucket.
                let bucket = body
                    .bucket_name
                    .clone()
                    .or_else(|| target_folder_bucket.clone())
                    .or(uf.bucket_name.clone());

                // Copying out of a bucket requires download permission on the
                // SOURCE bucket, otherwise download restrictions could be
                // bypassed by copying a file into a writable bucket.
                if let Some(ref source_bucket) = uf.bucket_name {
                    if !can_download_on(&accessible, source_bucket) {
                        failed += 1;
                        errors.push(format!(
                            "{}: no download permission for bucket '{}'",
                            uf.original_name, source_bucket
                        ));
                        continue;
                    }
                }

                // Copying requires upload permission on the *effective* target
                // bucket, whether or not it differs from the source. An empty
                // bucket name would skip the ACL check and orphan the copy, so
                // reject it outright.
                let Some(target) = bucket.as_deref() else {
                    failed += 1;
                    errors.push(format!("{}: no target bucket", uf.original_name));
                    continue;
                };
                if target.is_empty() {
                    failed += 1;
                    errors.push(format!("{}: invalid empty target bucket", uf.original_name));
                    continue;
                }
                if auth_user.require_bot_bucket(target).is_err() {
                    failed += 1;
                    errors.push(format!(
                        "{}: no permission for bucket '{}'",
                        uf.original_name, target
                    ));
                    continue;
                }
                if !can_upload_on(&accessible, target) {
                    failed += 1;
                    errors.push(format!(
                        "{}: no upload permission for bucket '{}'",
                        uf.original_name, target
                    ));
                    continue;
                }

                // A bot copying a file to the bucket root must be allowed to
                // access the root path.
                if body.folder_id.is_none() {
                    if let Some(bot) = &auth_user.bot {
                        if !bot.path_allowed(target, "") {
                            failed += 1;
                            errors.push(format!(
                                "{}: bot cannot copy to the root of bucket '{}'",
                                uf.original_name, target
                            ));
                            continue;
                        }
                    }
                }

                let (copy_name, copy_file_id, materialized) =
                    match prepare_copy(&state, &auth_user.username, &uf, target, body.folder_id)
                        .await
                    {
                        Ok(v) => v,
                        Err(e) => {
                            failed += 1;
                            errors.push(format!("{}: {}", uf.original_name, e));
                            continue;
                        }
                    };

                let file = match FileRepository::find_by_id(state.db.pool(), uf.file_id).await {
                    Ok(Some(f)) => f,
                    _ => {
                        failed += 1;
                        errors.push(format!("{}: file data not found", uf.original_name));
                        continue;
                    }
                };

                // Per-bucket storage limit check (the global quota is enforced
                // atomically by charge_storage just before the insert).
                if let Some(b) = bucket.as_deref() {
                    if !b.is_empty() {
                        if let Some(acl) = accessible.iter().find(|a| a.name.as_str() == b) {
                            let bucket_used = UserFileRepository::sum_active_size_by_user_and_bucket(
                                state.db.pool(),
                                auth_user.user_id,
                                b,
                            )
                            .await?;
                            if !bucket_limit_allows(acl, bucket_used, file.size) {
                                failed += 1;
                                errors.push(format!(
                                    "{}: bucket '{}' storage limit exceeded",
                                    uf.original_name, b
                                ));
                                continue;
                            }
                        }
                    }
                }

                let mut record = UserFileRecord::new(
                    auth_user.user_id,
                    copy_file_id,
                    copy_name,
                    uf.mime_type.clone(),
                    bucket,
                );
                record.folder_id = body.folder_id;
                // Charge quota atomically per item BEFORE creating the reference
                // (compensating on failure). The previous approach checked each
                // item against a single stale snapshot and wrote the aggregate
                // afterwards, so a batch whose items individually fit but summed
                // over the quota all succeeded (quota bypass), and concurrent
                // requests lost updates.
                if !UserRepository::charge_storage(state.db.pool(), auth_user.user_id, file.size).await? {
                    failed += 1;
                    errors.push(format!("{}: storage quota exceeded", uf.original_name));
                    continue;
                }
                match UserFileRepository::create(state.db.pool(), record).await {
                    Ok(_) => {
                        // A materialized native copy already owns its blob and
                        // starts with ref_count 1; a dedup copy shares the source
                        // row and must be counted here.
                        if !materialized {
                            FileRepository::update_ref_count(state.db.pool(), uf.file_id, 1)
                                .await?;
                        }
                        success += 1;
                    }
                    Err(e) => {
                        let _ = UserRepository::release_storage(
                            state.db.pool(),
                            auth_user.user_id,
                            file.size,
                        )
                        .await;
                        if materialized {
                            discard_materialized_file(&state, copy_file_id).await;
                        }
                        failed += 1;
                        errors.push(format!("{}: {}", uf.original_name, e));
                    }
                }
            }
            _ => { failed += 1; errors.push(format!("file {} not found", file_id)); }
        }
    }

    Ok(Json(BatchResultResponse {
        success,
        failed,
        errors,
    }))
}

/// Batch delete multiple files.
pub async fn batch_delete(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(body): Json<BatchDeleteRequest>,
) -> AppResult<Json<BatchResultResponse>> {
    auth_user.require_scope("files:delete")?;
    auth_user.require_bot_capability(BotCapability::Delete)?;
    if body.file_ids.is_empty() {
        return Err(AppError::BadRequest("file_ids cannot be empty".into()));
    }
    if body.file_ids.len() > MAX_BATCH_IDS {
        return Err(AppError::BadRequest(format!(
            "too many file ids (maximum {MAX_BATCH_IDS})"
        )));
    }

    let accessible = accessible_buckets(&state, auth_user.user_id).await?;

    let mut success = 0usize;
    let mut failed = 0usize;
    let mut errors = Vec::new();

    for file_id in &body.file_ids {
        match UserFileRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, *file_id).await {
            Ok(Some(uf)) => {
                // A bot may only delete files it is allowed to access.
                if require_bot_file_access(&state, &auth_user, &uf).await.is_err() {
                    failed += 1;
                    errors.push(format!("{}: no permission", uf.original_name));
                    continue;
                }
                // Check can_upload permission for the bucket
                let can_delete = if let Some(ref bn) = uf.bucket_name {
                    can_upload_on(&accessible, bn)
                } else {
                    true
                };

                if !can_delete {
                    failed += 1;
                    errors.push(format!("{}: no permission", uf.original_name));
                    continue;
                }

                // Soft-delete: mark as deleted, release storage quota
                match UserFileRepository::delete(state.db.pool(), uf.id).await {
                    Ok(true) => {
                        // Release storage quota for the deleted file
                        if let Ok(Some(f)) =
                            FileRepository::find_by_id(state.db.pool(), uf.file_id).await
                        {
                            let _ = UserRepository::release_storage(
                                state.db.pool(),
                                auth_user.user_id,
                                f.size,
                            )
                            .await;
                        }
                        // Remove shares for this file
                        let _ = ShareRepository::delete_by_item(
                            state.db.pool(),
                            SharedItemType::File,
                            uf.id,
                        )
                        .await;
                        success += 1
                    }
                    _ => { failed += 1; errors.push(format!("{}: delete failed", uf.original_name)); }
                }
            }
            _ => { failed += 1; errors.push(format!("file {} not found", file_id)); }
        }
    }

    Ok(Json(BatchResultResponse {
        success,
        failed,
        errors,
    }))
}

// ── Trash ──

/// List the current user's trashed folders and files (with hierarchy preserved).
pub async fn list_trash(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> AppResult<Json<TrashListDto>> {
    auth_user.require_scope("files:read")?;

    // All trashed folders for this user
    let trashed_folders = FolderRepository::list_trashed_by_user(state.db.pool(), auth_user.user_id).await?;
    let folders: Vec<TrashFolderDto> = trashed_folders
        .into_iter()
        .map(|f| TrashFolderDto {
            folder_id: f.id,
            name: f.name,
            parent_id: f.parent_id,
            bucket_name: f.bucket_name,
            deleted_at: f.deleted_at.unwrap_or_else(chrono::Utc::now),
        })
        .collect();

    // All trashed files for this user (includes files deleted individually
    // AND files deleted as part of a folder deletion).
    let (rows, _total) =
        UserFileRepository::list_trashed_by_user(state.db.pool(), auth_user.user_id, 0, 10000)
            .await?;

    let files: Vec<TrashFileDto> = rows
        .into_iter()
        .map(|(uf, hash, size)| TrashFileDto {
            user_file_id: uf.id,
            name: uf.original_name,
            hash,
            size,
            mime_type: uf.mime_type,
            deleted_at: uf.deleted_at.unwrap_or_else(chrono::Utc::now),
            bucket_name: uf.bucket_name,
            folder_id: uf.folder_id,
        })
        .collect();

    Ok(Json(TrashListDto { folders, files }))
}

/// Restore a file from the trash bin. Optionally specify a destination folder_id
/// within the same bucket (None = restore to original location).
pub async fn restore_trash_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<RestoreTrashRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;

    let user_file = UserFileRepository::find_trashed_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found in trash".into()))?;

    // Restoring re-activates the file in its bucket, which is a write to that
    // bucket, so upload permission is required (matches upload/delete_file).
    if let Some(ref bucket_name) = user_file.bucket_name {
        let accessible = accessible_buckets(&state, auth_user.user_id).await?;
        if !can_upload_on(&accessible, bucket_name) {
            return Err(AppError::Forbidden(format!(
                "cannot restore files into bucket '{}'",
                bucket_name
            )));
        }
    }

    // If a destination folder is specified, verify it exists and belongs to the same bucket
    if let Some(dest_folder_id) = body.folder_id {
        let dest_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            dest_folder_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("destination folder not found".into()))?;

        // Ensure the folder is in the same bucket as the file
        if dest_folder.bucket_name != user_file.bucket_name.as_deref().unwrap_or("default") {
            return Err(AppError::BadRequest(
                "destination folder must be in the same bucket as the file".into(),
            ));
        }

        // Move the file to the new folder
        UserFileRepository::restore_to_folder(state.db.pool(), user_file.id, Some(dest_folder_id)).await?;
    } else {
        // Restore to original location (may have an orphaned folder_id — that's OK,
        // the file will appear at bucket root if the original folder was also deleted)
        UserFileRepository::restore(state.db.pool(), user_file.id).await?;
    }

    // Re-charge storage quota
    let file = FileRepository::find_by_id(state.db.pool(), user_file.file_id)
        .await?
        .ok_or_else(|| AppError::Internal("physical file not found after restore".into()))?;
    if !UserRepository::charge_storage(state.db.pool(), auth_user.user_id, file.size).await? {
        // Restore failed due to quota - revert the file back to trash state
        UserFileRepository::delete(state.db.pool(), user_file.id).await?;
        return Err(AppError::BadRequest("storage quota exceeded".into()));
    }

    Ok(Json(MessageResponse {
        message: format!("file '{}' restored", user_file.original_name),
    }))
}

/// Restore a folder from the trash bin (and all its trashed children).
/// Optionally specify a new parent folder_id within the same bucket.
pub async fn restore_trash_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<RestoreTrashRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;

    let folder = FolderRepository::find_trashed_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("folder not found in trash".into()))?;

    // Restoring the folder tree re-activates files within its bucket, so
    // upload permission on that bucket is required (matches create_folder and
    // restore_trash_file).
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &folder.bucket_name) {
        return Err(AppError::Forbidden(format!(
            "cannot restore folders in bucket '{}'",
            folder.bucket_name
        )));
    }

    // If a destination parent is specified, verify it's in the same bucket
    if let Some(dest_parent_id) = body.folder_id {
        let dest_folder = FolderRepository::find_by_user_and_id(
            state.db.pool(),
            auth_user.user_id,
            dest_parent_id,
        )
        .await?
        .ok_or_else(|| AppError::NotFound("destination folder not found".into()))?;

        if dest_folder.bucket_name != folder.bucket_name {
            return Err(AppError::BadRequest(
                "destination folder must be in the same bucket".into(),
            ));
        }
    }

    // Restore the folder itself
    FolderRepository::restore(state.db.pool(), folder.id).await?;

    // Optionally move to a new parent
    if let Some(dest_parent_id) = body.folder_id {
        FolderRepository::move_folder(state.db.pool(), folder.id, Some(dest_parent_id)).await?;
    }

    // Restore all descendant trashed folders (recursive)
    restore_descendant_folders(state.db.pool(), &folder).await?;

    // Restore all trashed files that were in this folder tree
    restore_files_in_folder_tree(state.db.pool(), auth_user.user_id, &folder).await?;

    // Re-charge storage for ALL restored files in the tree (every level),
    // mirroring what delete_folder released when the folder was trashed.
    let total_size: i64 = sqlx::query_as::<_, (i64,)>(
        r#"SELECT COALESCE(SUM(f.size), 0)::BIGINT
           FROM user_files uf
           JOIN files f ON uf.file_id = f.id
           WHERE uf.user_id = $1 AND uf.deleted_at IS NULL
             AND uf.folder_id IN (
               WITH RECURSIVE tree(id) AS (
                 SELECT id FROM user_folders WHERE id = $2
                 UNION ALL
                 SELECT uf2.id FROM user_folders uf2
                 INNER JOIN tree t ON uf2.parent_id = t.id
               )
               SELECT id FROM tree
             )"#,
    )
    .bind(auth_user.user_id.to_string())
    .bind(folder.id.to_string())
    .fetch_one(state.db.pool())
    .await
    .map(|(size,)| size)
    .unwrap_or(0);

    if total_size > 0 {
        if !UserRepository::charge_storage(state.db.pool(), auth_user.user_id, total_size).await? {
            // Revert restoration on quota failure - move back to trash
            let _ = sqlx::query("UPDATE user_files SET deleted_at = NOW() WHERE user_id = $1 AND deleted_at IS NULL AND folder_id IN (WITH RECURSIVE tree(id) AS (SELECT id FROM user_folders WHERE id = $2 UNION ALL SELECT uf2.id FROM user_folders uf2 INNER JOIN tree t ON uf2.parent_id = t.id) SELECT id FROM tree)")
                .bind(auth_user.user_id.to_string())
                .bind(folder.id.to_string())
                .execute(state.db.pool())
                .await;
            let _ = sqlx::query("UPDATE user_folders SET deleted_at = NOW() WHERE id IN (WITH RECURSIVE tree(id) AS (SELECT id FROM user_folders WHERE id = $1 UNION ALL SELECT uf2.id FROM user_folders uf2 INNER JOIN tree t ON uf2.parent_id = t.id) SELECT id FROM tree)")
                .bind(folder.id.to_string())
                .execute(state.db.pool())
                .await;
            return Err(AppError::BadRequest("storage quota exceeded".into()));
        }
    }

    Ok(Json(MessageResponse {
        message: format!("folder '{}' and its contents restored", folder.name),
    }))
}

/// Recursively restore all descendant trashed folders of a given folder.
async fn restore_descendant_folders(
    pool: &sqlx::PgPool,
    folder: &crate::models::UserFolder,
) -> AppResult<()> {
    // Find all direct child folders that are trashed
    let child_rows: Vec<crate::db::rows::folder_row::FolderRow> = sqlx::query_as(
        "SELECT * FROM user_folders WHERE parent_id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(folder.id.to_string())
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Internal(format!("failed to query trashed child folders: {e}")))?;

    for row in child_rows {
        let child = crate::models::UserFolder::from(row);
        FolderRepository::restore(pool, child.id).await?;
        Box::pin(restore_descendant_folders(pool, &child)).await?;
    }

    Ok(())
}

/// Restore all soft-deleted files that belong to a folder tree.
async fn restore_files_in_folder_tree(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    folder: &crate::models::UserFolder,
) -> AppResult<()> {
    // Collect all descendant folder IDs (including the folder itself)
    let all_folder_ids: Vec<(String,)> = sqlx::query_as(
        r#"WITH RECURSIVE tree(id) AS (
               SELECT id FROM user_folders WHERE id = $1
               UNION ALL
               SELECT uf.id FROM user_folders uf
               INNER JOIN tree t ON uf.parent_id = t.id
           )
           SELECT id FROM tree"#,
    )
    .bind(folder.id.to_string())
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Internal(format!("failed to collect folder tree: {e}")))?;

    if all_folder_ids.is_empty() {
        return Ok(());
    }

    let folder_id_strs: Vec<String> = all_folder_ids.iter().map(|(id,)| id.clone()).collect();
    let placeholders: Vec<String> = folder_id_strs
        .iter()
        .enumerate()
        .map(|(i, _)| format!("${}", i + 2))
        .collect();
    let sql = format!(
        "UPDATE user_files SET deleted_at = NULL WHERE user_id = $1 AND folder_id IN ({}) AND deleted_at IS NOT NULL",
        placeholders.join(", ")
    );
    let mut query = sqlx::query(&sql).bind(user_id.to_string());
    for fid in &folder_id_strs {
        query = query.bind(fid);
    }
    let _ = query
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to restore files in folder tree: {e}")))?;

    Ok(())
}

/// Permanently delete a file from the trash bin (hard-delete the user_files row).
pub async fn permanent_delete_trash_file(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:delete")?;
    auth_user.require_bot_capability(BotCapability::Delete)?;

    let user_file = UserFileRepository::find_trashed_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("file not found in trash".into()))?;

    // Native buckets keep their disk tree in lockstep with the file manager, so
    // their blobs are purged immediately below instead of lingering for the GC.
    let native = match user_file.bucket_name.as_deref() {
        Some(name) => is_native_bucket(&state, name).await,
        None => false,
    };

    // Keep a tombstone row (purged_at) so the physical file stays
    // attributable in the admin orphans view (BLAKE3 buckets).
    UserFileRepository::mark_purged(state.db.pool(), user_file.id).await?;
    FileRepository::update_ref_count(state.db.pool(), user_file.file_id, -1).await?;

    if native {
        if let Ok(Some(file)) = FileRepository::find_by_id(state.db.pool(), user_file.file_id).await {
            if file.ref_count <= 0 {
                purge_native_file(&state, file.id).await;
            }
        }
    }

    Ok(Json(MessageResponse {
        message: format!("file '{}' permanently deleted", user_file.original_name),
    }))
}

/// Permanently delete a folder from the trash (hard-delete all trashed descendants first, then the folder).
pub async fn permanent_delete_trash_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:delete")?;
    auth_user.require_bot_capability(BotCapability::Delete)?;

    let folder = FolderRepository::find_trashed_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("folder not found in trash".into()))?;

    // Collect all descendant folder IDs (including the folder itself)
    let all_folder_ids: Vec<(String,)> = sqlx::query_as(
        r#"WITH RECURSIVE tree(id) AS (
               SELECT id FROM user_folders WHERE id = $1 AND deleted_at IS NOT NULL
               UNION ALL
               SELECT uf.id FROM user_folders uf
               INNER JOIN tree t ON uf.parent_id = t.id
               WHERE uf.deleted_at IS NOT NULL
           )
           SELECT id FROM tree"#,
    )
    .bind(id.to_string())
    .fetch_all(state.db.pool())
    .await
    .map_err(|e| AppError::Internal(format!("failed to collect folder tree: {e}")))?;

    if all_folder_ids.is_empty() {
        return Err(AppError::NotFound("folder not found in trash".into()));
    }

    let folder_id_strs: Vec<String> = all_folder_ids.iter().map(|(id,)| id.clone()).collect();

    // Native buckets mirror the file manager on disk, so remember the folder's
    // physical directory before its rows are removed and the blobs are purged.
    let native = is_native_bucket(&state, &folder.bucket_name).await;
    let native_dir = if native {
        let chain: Vec<String> = FolderRepository::get_path(state.db.pool(), folder.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        crate::storage::layout::native_folder_prefix(&auth_user.username, &chain).ok()
    } else {
        None
    };

    // Tombstone all trashed files in the folder tree and decrement ref_counts
    let purged_files = UserFileRepository::mark_purged_in_folders(
        state.db.pool(),
        auth_user.user_id,
        &folder_id_strs,
    )
    .await?;

    for file_id_str in &purged_files {
        if let Ok(file_id) = Uuid::parse_str(file_id_str) {
            let _ = FileRepository::update_ref_count(state.db.pool(), file_id, -1).await;
            if native {
                if let Ok(Some(file)) = FileRepository::find_by_id(state.db.pool(), file_id).await {
                    if file.ref_count <= 0 {
                        purge_native_file(&state, file.id).await;
                    }
                }
            }
        }
    }

    // Hard-delete all folders in the tree
    FolderRepository::hard_delete(state.db.pool(), folder.id).await?;
    // Hard-delete descendant folders
    if folder_id_strs.len() > 1 {
        let descendant_placeholders: Vec<String> = folder_id_strs[1..]
            .iter()
            .enumerate()
            .map(|(i, _)| format!("${}", i + 1))
            .collect();
        let del_sql = format!(
            "DELETE FROM user_folders WHERE id IN ({}) AND deleted_at IS NOT NULL",
            descendant_placeholders.join(", ")
        );
        let mut del_query = sqlx::query(&del_sql);
        for fid in &folder_id_strs[1..] {
            del_query = del_query.bind(fid);
        }
        let _ = del_query.execute(state.db.pool()).await;
    }

    // Remove the folder's physical directory as well: it may never have held a
    // file, or its last file was just purged above. Empty parents are pruned up
    // to the user's native root.
    if let Some(dir) = native_dir.as_deref() {
        let backend = {
            let storage = state.storage.read().await;
            storage.get(&folder.bucket_name)
        };
        if let Some(backend) = backend {
            let _ = backend.remove_empty_dirs(dir).await;
        }
    }

    Ok(Json(MessageResponse {
        message: format!("folder '{}' and its contents permanently deleted", folder.name),
    }))
}

// ── Folder CRUD ──

/// Create a new virtual folder.
pub async fn create_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(body): Json<CreateFolderRequest>,
) -> AppResult<Json<FolderDto>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Upload)?;
    let name = body.name.trim().to_string();
    validate_component_name(&name)
        .map_err(|e| AppError::BadRequest(format!("invalid folder name: {e}")))?;

    auth_user.require_bot_bucket(&body.bucket_name)?;

    // Verify bucket access (folder creation is a write operation)
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &body.bucket_name) {
        return Err(AppError::Forbidden(format!(
            "cannot create folders in bucket '{}'",
            body.bucket_name
        )));
    }

    // Verify the parent chain (if any): every ancestor must belong to the same
    // user and bucket, and nesting depth is capped to match resolve_path's
    // 32-segment limit so breadcrumb walks stay bounded.
    if let Some(mut current_id) = body.parent_id {
        let mut depth = 1usize;
        loop {
            let parent = FolderRepository::find_by_user_and_id(
                state.db.pool(),
                auth_user.user_id,
                current_id,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("parent folder not found".into()))?;

            // A bot must be able to reach the immediate parent (ancestor-aware).
            if depth == 1 {
                require_bot_folder_access_ancestors(&state, &auth_user, &parent).await?;
            }

            if parent.bucket_name != body.bucket_name {
                return Err(AppError::BadRequest(
                    "parent folder is in a different bucket".into(),
                ));
            }

            match parent.parent_id {
                Some(pid) => {
                    if depth >= 32 {
                        return Err(AppError::BadRequest(
                            "folder nesting too deep (maximum 32 levels)".into(),
                        ));
                    }
                    current_id = pid;
                    depth += 1;
                }
                None => break,
            }
        }
    } else if let Some(bot) = &auth_user.bot {
        // Root-level folder creation must be allowed by the bot's rules.
        if !bot.path_allowed(&body.bucket_name, "") {
            return Err(AppError::Forbidden(format!(
                "bot '{}' cannot create folders in the root of bucket '{}'",
                bot.name, body.bucket_name
            )));
        }
    }

    let record = FolderRecord::new(auth_user.user_id, body.bucket_name, name, body.parent_id);
    let folder = FolderRepository::create(state.db.pool(), record).await?;

    let file_count = FolderRepository::count_files(state.db.pool(), folder.id).await?;
    let folder_count = FolderRepository::count_subfolders(state.db.pool(), folder.id).await?;
    let total_size = FolderRepository::total_size_for_folders(state.db.pool(), &[folder.id])
        .await?
        .get(&folder.id.to_string())
        .copied()
        .unwrap_or(0);

    Ok(Json(FolderDto {
        id: folder.id,
        name: folder.name,
        parent_id: folder.parent_id,
        bucket_name: folder.bucket_name,
        created_at: folder.created_at,
        file_count,
        folder_count,
        total_size,
        is_shared: false,
        shared_by_username: None,
        shared_at: None,
    }))
}

/// List folder contents (subfolders + files) with breadcrumb path.
pub async fn list_folder_contents(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(params): Query<ListFilesParams>,
) -> AppResult<Json<FolderContentDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    let bucket = params.bucket.as_ref()
        .ok_or_else(|| AppError::BadRequest("bucket parameter is required".into()))?;
    auth_user.require_bot_bucket(bucket)?;

    let folder_id = params.folder_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());

    // The folder must belong to the user and to the requested bucket; otherwise
    // the breadcrumb walk would leak path information for folders the user can
    // see but that live in a different bucket.
    if let Some(fid) = folder_id {
        let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, fid)
            .await?
            .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
        if folder.bucket_name != *bucket {
            return Err(AppError::BadRequest(
                "folder is in a different bucket than requested".into(),
            ));
        }
        // A bot must be able to reach the folder it is listing.
        require_bot_folder_access_ancestors(&state, &auth_user, &folder).await?;
    } else {
        // A bot can only list the root when its rules cover the root path
        // (no rules, or an empty-path allow rule).
        if let Some(bot) = &auth_user.bot {
            if !bot.path_allowed(bucket, "") {
                return Err(AppError::Forbidden(format!(
                    "bot '{}' cannot list the root of bucket '{}'",
                    bot.name, bucket
                )));
            }
        }
    }

    // List subfolders
    let folders =
        FolderRepository::list_children(state.db.pool(), auth_user.user_id, bucket, folder_id)
            .await?;

    let folder_dtos: Vec<FolderDto> = {
        // Batch the per-folder counts and recursive sizes so listing N subfolders
        // costs 3 queries total instead of 2N+N.
        let folder_ids: Vec<Uuid> = folders.iter().map(|f| f.id).collect();
        let file_counts =
            FolderRepository::count_files_for_folders(state.db.pool(), &folder_ids).await?;
        let folder_counts =
            FolderRepository::count_subfolders_for_folders(state.db.pool(), &folder_ids).await?;
        let total_sizes =
            FolderRepository::total_size_for_folders(state.db.pool(), &folder_ids).await?;
        let mut dtos = Vec::new();
        for f in folders {
            let key = f.id.to_string();
            let file_count = file_counts.get(&key).copied().unwrap_or(0);
            let folder_count = folder_counts.get(&key).copied().unwrap_or(0);
            let total_size = total_sizes.get(&key).copied().unwrap_or(0);
            dtos.push(FolderDto {
                id: f.id,
                name: f.name,
                parent_id: f.parent_id,
                bucket_name: f.bucket_name,
                created_at: f.created_at,
                file_count,
                folder_count,
                total_size,
                is_shared: false,
                shared_by_username: None,
                shared_at: None,
            });
        }
        dtos
    };

    // Batch-check which folders are shared
    let folder_id_strs: Vec<String> = folder_dtos.iter().map(|f| f.id.to_string()).collect();
    let shared_folder_ids = ShareRepository::get_shared_folder_ids(state.db.pool(), &folder_id_strs).await.unwrap_or_default();
    let shared_folder_set: std::collections::HashSet<String> = shared_folder_ids.into_iter().collect();
    let mut folder_dtos = folder_dtos;
    for f in &mut folder_dtos {
        f.is_shared = shared_folder_set.contains(&f.id.to_string());
    }

    // Build breadcrumb path
    let path = if let Some(fid) = folder_id {
        let chain = FolderRepository::get_path(state.db.pool(), fid).await?;
        let mut breadcrumbs = vec![FolderBreadcrumb {
            id: None,
            name: "Root".into(),
        }];
        for (id, name) in chain {
            breadcrumbs.push(FolderBreadcrumb { id: Some(id), name });
        }
        breadcrumbs
    } else {
        vec![FolderBreadcrumb {
            id: None,
            name: "Root".into(),
        }]
    };

    Ok(Json(FolderContentDto {
        folders: folder_dtos,
        files: vec![], // files are fetched separately via list_files
        path,
    }))
}

/// List ALL folders in a bucket (flat list for building a tree on the client).
pub async fn list_all_folders(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(params): Query<ListFilesParams>,
) -> AppResult<Json<FolderTreeDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    let bucket = params.bucket.as_ref()
        .ok_or_else(|| AppError::BadRequest("bucket parameter is required".into()))?;
    auth_user.require_bot_bucket(bucket)?;

    let folders =
        FolderRepository::list_all_for_bucket(state.db.pool(), auth_user.user_id, bucket).await?;

    // Bots only see folders they can reach (the folder itself or one of its
    // ancestors is on their allow-list).
    let mut items: Vec<FolderTreeItem> = Vec::new();
    for f in folders {
        if require_bot_folder_access_ancestors(&state, &auth_user, &f).await.is_ok() {
            items.push(FolderTreeItem {
                id: f.id,
                name: f.name,
                parent_id: f.parent_id,
            });
        }
    }

    Ok(Json(FolderTreeDto { folders: items }))
}

#[derive(Debug, Deserialize)]
pub struct ResolvePathParams {
    pub bucket_id: Option<String>,
    pub path: Option<String>,
}

/// Resolve a folder path like "/Documents/Work" to a folder ID.
/// Used by the frontend to support deep-linking via query params.
/// Accepts `bucket_id` (UUID) + `path` (slash-separated).
/// Security:
///   - Requires authentication (AuthUser extractor)
///   - Path segments are matched via parameterized SQL (no injection)
///   - Each segment is scoped to user_id + bucket_name (no cross-user access)
///   - Segment length and count are capped to prevent abuse
///   - Empty/whitespace-only segments are rejected
pub async fn resolve_folder_path(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(params): Query<ResolvePathParams>,
) -> AppResult<Json<FolderResolveDto>> {
    auth_user.require_scope("files:read")?;
    auth_user.require_bot_capability(BotCapability::List)?;
    let bucket_id = params.bucket_id.as_ref()
        .ok_or_else(|| AppError::BadRequest("bucket_id parameter is required".into()))?;
    let path = params.path.as_ref()
        .ok_or_else(|| AppError::BadRequest("path parameter is required".into()))?;

    // Cap the raw path length so a huge input cannot force expensive splitting.
    if path.len() > 4096 {
        return Err(AppError::BadRequest("path is too long".into()));
    }

    // Validate bucket_id: must be a valid UUID
    let bucket_uuid = uuid::Uuid::parse_str(bucket_id)
        .map_err(|_| AppError::BadRequest("invalid bucket_id".into()))?;

    // The user must actually have access to the bucket: this avoids a bucket
    // existence oracle and prevents resolving paths in inaccessible buckets.
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    let bucket_name = accessible
        .iter()
        .find(|b| b.id == bucket_uuid.to_string())
        .map(|b| b.name.clone())
        .ok_or_else(|| AppError::NotFound("bucket not found".into()))?;

    let result =
        FolderRepository::resolve_path(state.db.pool(), auth_user.user_id, &bucket_name, path)
            .await?;

    match result {
        Some((folder_id, path_chain)) => {
            // A bot must be able to reach the resolved folder.
            if auth_user.bot.is_some() {
                let folder = FolderRepository::find_by_user_and_id(
                    state.db.pool(),
                    auth_user.user_id,
                    folder_id,
                )
                .await?
                .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
                require_bot_folder_access_ancestors(&state, &auth_user, &folder).await?;
            }

            let breadcrumbs: Vec<FolderBreadcrumb> = path_chain
                .into_iter()
                .map(|(id, name)| FolderBreadcrumb {
                    id: if id.is_nil() { None } else { Some(id) },
                    name,
                })
                .collect();

            Ok(Json(FolderResolveDto {
                folder_id,
                path: breadcrumbs,
            }))
        }
        None => Err(AppError::NotFound("folder path not found".into())),
    }
}

/// Rename a folder.
pub async fn rename_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<RenameFolderRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Edit)?;
    let name = body.name.trim().to_string();
    validate_component_name(&name)
        .map_err(|e| AppError::BadRequest(format!("invalid folder name: {e}")))?;

    let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
    require_bot_folder_access_ancestors(&state, &auth_user, &folder).await?;

    // Renaming mutates the folder within its bucket, so write (upload)
    // permission on that bucket is required (matches create/delete_folder).
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &folder.bucket_name) {
        return Err(AppError::Forbidden(format!(
            "cannot rename folders in bucket '{}'",
            folder.bucket_name
        )));
    }

    let old_chain: Vec<String> = FolderRepository::get_path(state.db.pool(), folder.id)
        .await?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let mut new_chain = old_chain.clone();
    if let Some(leaf) = new_chain.last_mut() {
        *leaf = name.clone();
    }

    FolderRepository::update_name(state.db.pool(), folder.id, &name).await?;

    // Native buckets mirror the file manager: re-key the folder subtree so the
    // on-disk tree follows the rename.
    if let Some(bucket) =
        BucketRepository::find_by_name(state.db.pool(), &folder.bucket_name).await?
    {
        if is_bucket_native(&bucket) {
            if let Err(e) = rekey_native_subtree(
                &state,
                &folder.bucket_name,
                &auth_user.username,
                &old_chain,
                &new_chain,
            )
            .await
            {
                // Roll the rename back so the database never disagrees with a
                // partially moved disk tree.
                let _ =
                    FolderRepository::update_name(state.db.pool(), folder.id, &folder.name).await;
                return Err(e);
            }
        }
    }

    Ok(Json(MessageResponse {
        message: format!("folder renamed to '{name}'"),
    }))
}

/// Delete a folder. Children are moved to the parent (or root).
pub async fn delete_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:delete")?;
    auth_user.require_bot_capability(BotCapability::Delete)?;
    let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
    require_bot_folder_access_ancestors(&state, &auth_user, &folder).await?;

    // Deleting a folder soft-deletes every file in it, so it requires write
    // access to the folder's bucket (matches delete_file semantics).
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &folder.bucket_name) {
        return Err(AppError::Forbidden(format!(
            "cannot delete folders in bucket '{}'",
            folder.bucket_name
        )));
    }

    // Calculate total size of files in this folder (and descendants) before
    // deleting, so we can release storage quota.
    let total_size: i64 = sqlx::query_as::<_, (i64,)>(
        r#"SELECT COALESCE(SUM(f.size), 0)::BIGINT
           FROM user_files uf
           JOIN files f ON uf.file_id = f.id
           WHERE uf.user_id = $1 AND uf.deleted_at IS NULL
             AND uf.folder_id IN (
               WITH RECURSIVE tree(id) AS (
                 SELECT id FROM user_folders WHERE id = $2
                 UNION ALL
                 SELECT uf2.id FROM user_folders uf2
                 INNER JOIN tree t ON uf2.parent_id = t.id
               )
               SELECT id FROM tree
             )"#,
    )
    .bind(auth_user.user_id.to_string())
    .bind(id.to_string())
    .fetch_one(state.db.pool())
    .await
    .map(|(size,)| size)
    .unwrap_or(0);

    FolderRepository::delete(state.db.pool(), folder.id).await?;

    // Release storage quota for all files soft-deleted by the folder delete
    if total_size > 0 {
        let _ = UserRepository::release_storage(state.db.pool(), auth_user.user_id, total_size).await;
    }

    // Remove all shares for this folder and its descendants
    {
        let all_folder_ids = FolderRepository::list_descendant_ids(state.db.pool(), folder.id).await.unwrap_or_default();
        let mut share_folder_ids = vec![folder.id.to_string()];
        share_folder_ids.extend(all_folder_ids.iter().map(|id| id.to_string()));
        let _ = ShareRepository::delete_by_folder_ids(state.db.pool(), &share_folder_ids).await;

        // Remove shares for all files in the folder tree
        if !share_folder_ids.is_empty() {
            let file_ids = UserFileRepository::list_ids_in_folders(
                state.db.pool(),
                auth_user.user_id,
                &share_folder_ids,
            )
            .await
            .unwrap_or_default();
            let _ = ShareRepository::delete_by_user_file_ids(state.db.pool(), &file_ids).await;
        }
    }

    Ok(Json(MessageResponse {
        message: format!("folder '{}' deleted", folder.name),
    }))
}

/// Move a folder to a new parent (or root if folder_id is null).
pub async fn move_folder(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<MoveFolderRequest>,
) -> AppResult<Json<MessageResponse>> {
    auth_user.require_scope("files:write")?;
    auth_user.require_bot_capability(BotCapability::Edit)?;
    let folder = FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, id)
        .await?
        .ok_or_else(|| AppError::NotFound("folder not found".into()))?;
    require_bot_folder_access_ancestors(&state, &auth_user, &folder).await?;
    auth_user.require_bot_bucket(&folder.bucket_name)?;

    // Re-parenting a folder mutates the folder tree inside its bucket, so
    // upload permission on that bucket is required (matches create/delete
    // folder semantics). A download-only user must not be able to reorganise
    // folders in a read-only bucket.
    let accessible = accessible_buckets(&state, auth_user.user_id).await?;
    if !can_upload_on(&accessible, &folder.bucket_name) {
        return Err(AppError::Forbidden(format!(
            "cannot move folders in bucket '{}'",
            folder.bucket_name
        )));
    }

    // The target folder must belong to the same user and the same bucket, so
    // folders can never end up nested across buckets.
    if let Some(mut target_id) = body.folder_id {
        let target =
            FolderRepository::find_by_user_and_id(state.db.pool(), auth_user.user_id, target_id)
                .await?
                .ok_or_else(|| AppError::NotFound("target folder not found".into()))?;
        require_bot_folder_access_ancestors(&state, &auth_user, &target).await?;

        if target.bucket_name != folder.bucket_name {
            return Err(AppError::BadRequest(
                "cannot move folder into a folder of a different bucket".into(),
            ));
        }

        // Cap the resulting ancestor-chain depth (matches resolve_path's
        // 32-segment limit) so breadcrumb walks stay bounded.
        let mut depth = 1usize;
        loop {
            match FolderRepository::find_by_user_and_id(
                state.db.pool(),
                auth_user.user_id,
                target_id,
            )
            .await?
            {
                Some(f) => match f.parent_id {
                    Some(pid) => {
                        if depth >= 32 {
                            return Err(AppError::BadRequest(
                                "folder nesting too deep (maximum 32 levels)".into(),
                            ));
                        }
                        target_id = pid;
                        depth += 1;
                    }
                    None => break,
                },
                None => break,
            }
        }
    }

    let old_path = FolderRepository::get_path(state.db.pool(), folder.id).await?;
    let old_chain: Vec<String> = old_path.into_iter().map(|(_, n)| n).collect();
    let new_parent_chain = folder_chain_names(&state, body.folder_id).await?;

    FolderRepository::move_folder(state.db.pool(), folder.id, body.folder_id).await?;

    // Native buckets mirror the file manager: re-key the moved subtree.
    if let Some(bucket) =
        BucketRepository::find_by_name(state.db.pool(), &folder.bucket_name).await?
    {
        if is_bucket_native(&bucket) {
            let mut new_chain = new_parent_chain;
            new_chain.push(folder.name.clone());
            if let Err(e) = rekey_native_subtree(
                &state,
                &folder.bucket_name,
                &auth_user.username,
                &old_chain,
                &new_chain,
            )
            .await
            {
                let _ = FolderRepository::move_folder(state.db.pool(), folder.id, folder.parent_id)
                    .await;
                return Err(e);
            }
        }
    }

    // Shares are materialised per folder/file at share time, so a folder moved
    // out of a shared tree must not keep the recipients' access. Revoke the
    // subtree's shares; items that remain under a shared ancestor keep access
    // via the ancestor-folder checks in the sharing handlers.
    {
        let all_folder_ids = FolderRepository::list_descendant_ids(state.db.pool(), folder.id)
            .await
            .unwrap_or_default();
        let mut share_folder_ids = vec![folder.id.to_string()];
        share_folder_ids.extend(all_folder_ids.iter().map(|id| id.to_string()));
        let _ = ShareRepository::delete_by_folder_ids(state.db.pool(), &share_folder_ids).await;
        let file_ids = UserFileRepository::list_ids_in_folders(
            state.db.pool(),
            auth_user.user_id,
            &share_folder_ids,
        )
        .await
        .unwrap_or_default();
        let _ = ShareRepository::delete_by_user_file_ids(state.db.pool(), &file_ids).await;
    }

    let target = match body.folder_id {
        Some(_) => "moved",
        None => "moved to root",
    };

    Ok(Json(MessageResponse {
        message: format!("folder '{}' {}", folder.name, target),
    }))
}
