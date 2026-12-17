//! End-to-end tests for resumable chunked uploads.
//!
//! Large files are uploaded as a session (`POST /api/files/uploads`), one raw
//! request per chunk (`PUT .../chunks/:index`), and finalized with
//! `POST .../complete`. Completion reuses the single-request upload pipeline:
//! permissions, quotas, dedup, native layout and bot limits all apply.

mod helpers;

use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use http_body_util::BodyExt;
use keystone::db::repos::{
    BucketRepository, FileRepository, GroupRepository, StorageObjectRepository,
    UploadSessionRepository,
};
use keystone::models::UserRole;
use keystone::utils::workers::uploads::cleanup_expired_uploads;
use keystone::AppState;
use serde_json::{json, Value};
use uuid::Uuid;

struct Harness {
    app: axum::Router,
    state: Arc<AppState>,
    temp: tempfile::TempDir,
    token: String,
    username: String,
    user_id: Uuid,
}

async fn harness() -> Harness {
    let (state, temp) = helpers::build_test_state().await;
    helpers::reset_db(&state.db).await;
    let app = keystone::api_routes()
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state.clone());

    let (user_id, username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let token = helpers::login_user(&app, &email, &password).await;

    Harness {
        app,
        state,
        temp,
        token,
        username,
        user_id,
    }
}

async fn create_bucket(h: &Harness, name: &str, use_blake3: bool) -> std::path::PathBuf {
    let (_, _, email, password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &email, &password).await;

    let path = h.temp.path().join(format!("{name}_dir"));
    let body = json!({
        "name": name,
        "path": path.to_string_lossy(),
        "use_blake3": use_blake3,
    });
    let resp = helpers::json_post_auth(&h.app, "/api/admin/buckets", &body, &admin_token).await;
    assert_eq!(resp.status(), 200, "bucket creation failed");

    let bucket = BucketRepository::find_by_name(h.state.db.pool(), name)
        .await
        .unwrap()
        .expect("bucket row");
    let group = GroupRepository::create(
        h.state.db.pool(),
        &format!("grp_{}", &Uuid::new_v4().to_string()[..8]),
    )
    .await
    .unwrap();
    GroupRepository::add_bucket(h.state.db.pool(), &group.id, &bucket.id, 0)
        .await
        .unwrap();
    GroupRepository::add_member(h.state.db.pool(), &group.id, &h.user_id.to_string())
        .await
        .unwrap();

    path
}

async fn create_session(
    app: &axum::Router,
    token: &str,
    body: Value,
) -> axum::http::Response<Body> {
    async fn inner(app: axum::Router, token: String, body: Value) -> axum::http::Response<Body> {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/files/uploads")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        tower::ServiceExt::oneshot(app, request).await.unwrap()
    }
    inner(app.clone(), token.to_string(), body).await
}

async fn put_chunk(
    app: &axum::Router,
    token: &str,
    session_id: &str,
    index: u32,
    body: &[u8],
) -> axum::http::Response<Body> {
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/api/files/uploads/{session_id}/chunks/{index}"))
        .header("content-type", "application/octet-stream")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(Bytes::from(body.to_vec())))
        .unwrap();
    tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .unwrap()
}

async fn get_session(
    app: &axum::Router,
    token: &str,
    session_id: &str,
) -> axum::http::Response<Body> {
    let request = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/files/uploads/{session_id}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .unwrap()
}

async fn complete_session(
    app: &axum::Router,
    token: &str,
    session_id: &str,
    body: Option<Value>,
) -> axum::http::Response<Body> {
    let mut builder = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/files/uploads/{session_id}/complete"))
        .header("authorization", format!("Bearer {token}"));
    let req_body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let request = builder.body(req_body).unwrap();
    tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .unwrap()
}

async fn cancel_session(
    app: &axum::Router,
    token: &str,
    session_id: &str,
) -> axum::http::Response<Body> {
    let request = axum::http::Request::builder()
        .method("DELETE")
        .uri(format!("/api/files/uploads/{session_id}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .unwrap()
}

async fn response_json(resp: axum::http::Response<Body>) -> Value {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "invalid JSON response (status {status}): {e}: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

fn multipart_single(
    body: &[u8],
    filename: &str,
    bucket: &str,
) -> (String, Body) {
    let boundary = "----chunkeduploadlegacy";
    let mut out = Vec::new();
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    out.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
    out.extend_from_slice(body);
    out.extend_from_slice(b"\r\n");

    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(b"Content-Disposition: form-data; name=\"bucket\"\r\n\r\n");
    out.extend_from_slice(bucket.as_bytes());
    out.extend_from_slice(b"\r\n");

    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(b"Content-Disposition: form-data; name=\"on_conflict\"\r\n\r\n");
    out.extend_from_slice(b"reject\r\n");
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (
        format!("multipart/form-data; boundary={boundary}"),
        Body::from(Bytes::from(out)),
    )
}

fn sample_data(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..len {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        v.push((x >> 24) as u8);
    }
    v
}

const MIN_CHUNK: usize = 64 * 1024;

async fn create_basic_session(
    app: &axum::Router,
    token: &str,
    name: &str,
    size: usize,
    bucket: &str,
    on_conflict: &str,
) -> Value {
    let resp = create_session(
        app,
        token,
        json!({
            "name": name,
            "size": size,
            "bucket": bucket,
            "on_conflict": on_conflict,
            "chunk_size": MIN_CHUNK,
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    response_json(resp).await
}

async fn upload_all_chunks(
    app: &axum::Router,
    token: &str,
    session_id: &str,
    data: &[u8],
    chunk_size: usize,
) {
    let mut index = 0u32;
    let mut offset = 0usize;
    while offset < data.len() {
        let end = (offset + chunk_size).min(data.len());
        let resp = put_chunk(app, token, session_id, index, &data[offset..end]).await;
        assert_eq!(resp.status(), 200, "chunk {index} failed");
        offset = end;
        index += 1;
    }
}

#[tokio::test]
async fn test_chunked_upload_flow_resume_dedup_and_idempotent_complete() {
    let h = harness().await;
    create_bucket(&h, "blake", true).await;
    let data = sample_data(200_000);
    let expected_hash = blake3::hash(&data);
    let expected_hash = hex::encode(expected_hash.as_bytes());

    let session = create_basic_session(&h.app, &h.token, "big.bin", data.len(), "blake", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    assert_eq!(session["status"], "active");
    assert_eq!(session["chunk_size"], MIN_CHUNK as u64);
    assert_eq!(session["total_chunks"], 4);
    assert_eq!(session["received_chunks"].as_array().unwrap().len(), 0);

    // Upload chunks out of order and retry one.
    let chunk = MIN_CHUNK;
    for index in [2u32, 0, 3, 1, 1] {
        let start = index as usize * chunk;
        let end = (start + chunk).min(data.len());
        let resp = put_chunk(&h.app, &h.token, &id, index, &data[start..end]).await;
        assert_eq!(resp.status(), 200, "chunk {index}");
        let json = response_json(resp).await;
        assert_eq!(json["chunk_index"], index);
        assert_eq!(json["total_chunks"], 4);
    }

    let resp = get_session(&h.app, &h.token, &id).await;
    assert_eq!(resp.status(), 200);
    let status = response_json(resp).await;
    assert_eq!(status["received_chunks"], json!([0, 1, 2, 3]));
    assert_eq!(status["received_bytes"], data.len() as u64);
    assert_eq!(status["status"], "active");

    // Completing before all chunks is rejected and leaves the session resumable.
    let partial = create_basic_session(&h.app, &h.token, "partial.bin", data.len(), "blake", "rename").await;
    let partial_id = partial["id"].as_str().unwrap().to_string();
    let resp = put_chunk(&h.app, &h.token, &partial_id, 0, &data[..chunk]).await;
    assert_eq!(resp.status(), 200);
    let resp = complete_session(&h.app, &h.token, &partial_id, Some(json!({}))).await;
    assert_eq!(resp.status(), 400);
    let resp = get_session(&h.app, &h.token, &partial_id).await;
    let partial_status = response_json(resp).await;
    assert_eq!(partial_status["status"], "active");
    let resp = cancel_session(&h.app, &h.token, &partial_id).await;
    assert_eq!(resp.status(), 200);

    // Complete the full upload.
    let resp = complete_session(&h.app, &h.token, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 200);
    let done = response_json(resp).await;
    assert_eq!(done["duplicate"], false);
    assert_eq!(done["file"]["name"], "big.bin");
    assert_eq!(done["file"]["size"], data.len() as u64);
    assert_eq!(done["file"]["hash"], expected_hash);
    let user_file_id = done["file"]["user_file_id"].as_str().unwrap().to_string();

    // Completed status reports the result, and staging is gone.
    let resp = get_session(&h.app, &h.token, &id).await;
    let status = response_json(resp).await;
    assert_eq!(status["status"], "completed");
    assert_eq!(status["file"]["name"], "big.bin");
    assert_eq!(status["duplicate"], false);
    let staging = h.state.config.storage.upload_staging_root().join(&id);
    assert!(!staging.exists(), "staging dir should be removed after completion");

    // Completing again is idempotent.
    let resp = complete_session(&h.app, &h.token, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 200);
    let again = response_json(resp).await;
    assert_eq!(again["file"]["user_file_id"], user_file_id);
    assert_eq!(again["duplicate"], false);

    // Download through the API returns the original bytes.
    let resp = helpers::get_auth(
        &h.app,
        &format!("/api/files/{user_file_id}/download"),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), data.as_slice());

    // Legacy single-request upload of the same content deduplicates.
    let (content_type, body) = multipart_single(&data, "small.bin", "blake");
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/files")
        .header("content-type", content_type)
        .header("authorization", format!("Bearer {}", h.token))
        .body(body)
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 200);
    let single = response_json(resp).await;
    assert_eq!(single["duplicate"], true);
    assert_eq!(single["file"]["hash"], expected_hash);
}

#[tokio::test]
async fn test_chunk_validation_and_resumed_upload() {
    let h = harness().await;
    create_bucket(&h, "val", true).await;
    let data = sample_data(150_000);

    let session = create_basic_session(&h.app, &h.token, "valid.bin", data.len(), "val", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();

    // Out-of-range index.
    let resp = put_chunk(&h.app, &h.token, &id, 3, &data[..10]).await;
    assert_eq!(resp.status(), 400);

    // Short chunk rejected.
    let resp = put_chunk(&h.app, &h.token, &id, 0, &data[..100]).await;
    assert_eq!(resp.status(), 400);

    // Oversized chunk rejected.
    let too_big = vec![0u8; MIN_CHUNK + 1];
    let resp = put_chunk(&h.app, &h.token, &id, 0, &too_big).await;
    assert_eq!(resp.status(), 400);

    // After failed attempts the session is still active with no chunks received.
    let resp = get_session(&h.app, &h.token, &id).await;
    let status = response_json(resp).await;
    assert_eq!(status["status"], "active");
    assert!(status["received_chunks"].as_array().unwrap().is_empty());

    // Upload the first chunk, then "resume" by reading status and uploading the rest.
    let resp = put_chunk(&h.app, &h.token, &id, 0, &data[..MIN_CHUNK]).await;
    assert_eq!(resp.status(), 200);
    let resp = get_session(&h.app, &h.token, &id).await;
    let status = response_json(resp).await;
    assert_eq!(status["received_chunks"], json!([0]));
    let received: Vec<u32> = status["received_chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as u32)
        .collect();
    let total = status["total_chunks"].as_u64().unwrap() as u32;
    for index in 0..total {
        if received.contains(&index) {
            continue;
        }
        let start = index as usize * MIN_CHUNK;
        let end = (start + MIN_CHUNK).min(data.len());
        let resp = put_chunk(&h.app, &h.token, &id, index, &data[start..end]).await;
        assert_eq!(resp.status(), 200);
    }
    let resp = complete_session(&h.app, &h.token, &id, None).await;
    assert_eq!(resp.status(), 200);
    let done = response_json(resp).await;
    assert_eq!(done["file"]["name"], "valid.bin");
    assert_eq!(done["file"]["size"], data.len() as u64);
}

#[tokio::test]
async fn test_chunk_complete_conflict_override_without_reupload() {
    let h = harness().await;
    create_bucket(&h, "conf", true).await;
    let data = sample_data(80_000);

    // Seed an existing file with the same name and content.
    let session = create_basic_session(&h.app, &h.token, "dup.txt", data.len(), "conf", "reject").await;
    let first_id = session["id"].as_str().unwrap().to_string();
    upload_all_chunks(&h.app, &h.token, &first_id, &data, MIN_CHUNK).await;
    let resp = complete_session(&h.app, &h.token, &first_id, Some(json!({}))).await;
    assert_eq!(resp.status(), 200);

    // Second upload with the same name + content and on_conflict=reject.
    let session = create_basic_session(&h.app, &h.token, "dup.txt", data.len(), "conf", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    upload_all_chunks(&h.app, &h.token, &id, &data, MIN_CHUNK).await;
    let resp = complete_session(&h.app, &h.token, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 409);
    let err = response_json(resp).await;
    assert!(err["type"].as_str().unwrap().contains("FILE_ALREADY_EXISTS"));

    // The session stays active with every chunk still received.
    let resp = get_session(&h.app, &h.token, &id).await;
    let status = response_json(resp).await;
    assert_eq!(status["status"], "active");
    assert_eq!(status["received_chunks"].as_array().unwrap().len(), 2);

    // Retry completion with a new name: no chunks re-uploaded.
    let resp = complete_session(
        &h.app,
        &h.token,
        &id,
        Some(json!({ "name": "dup-renamed.txt", "on_conflict": "rename" })),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let done = response_json(resp).await;
    assert_eq!(done["file"]["name"], "dup-renamed.txt");
    assert_eq!(done["duplicate"], true);

    // Overwrite retry also works via complete override.
    let session = create_basic_session(&h.app, &h.token, "dup.txt", data.len(), "conf", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    upload_all_chunks(&h.app, &h.token, &id, &data, MIN_CHUNK).await;
    let resp = complete_session(
        &h.app,
        &h.token,
        &id,
        Some(json!({ "on_conflict": "overwrite" })),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let done = response_json(resp).await;
    assert_eq!(done["file"]["name"], "dup.txt");
}

#[tokio::test]
async fn test_chunked_upload_native_layout_and_no_dedup() {
    let h = harness().await;
    let bucket_path = create_bucket(&h, "native", false).await;
    let data = sample_data(70_000);

    let session = create_basic_session(&h.app, &h.token, "photo.jpg", data.len(), "native", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    upload_all_chunks(&h.app, &h.token, &id, &data, MIN_CHUNK).await;
    let resp = complete_session(&h.app, &h.token, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 200);
    let one = response_json(resp).await;
    assert_eq!(one["file"]["name"], "photo.jpg");
    assert_eq!(one["duplicate"], false);
    let file_id_one = Uuid::parse_str(one["file"]["id"].as_str().unwrap()).unwrap();

    let objects = StorageObjectRepository::find_by_file_id(h.state.db.pool(), file_id_one)
        .await
        .unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(
        objects[0].storage_path,
        format!("{}/photo.jpg", h.username)
    );
    assert!(bucket_path.join(&objects[0].storage_path).is_file());

    // Same content under another name is stored separately (native never dedups).
    let session = create_basic_session(&h.app, &h.token, "copy.jpg", data.len(), "native", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    upload_all_chunks(&h.app, &h.token, &id, &data, MIN_CHUNK).await;
    let resp = complete_session(&h.app, &h.token, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 200);
    let two = response_json(resp).await;
    assert_eq!(two["duplicate"], false);
    let file_id_two = Uuid::parse_str(two["file"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(file_id_one, file_id_two);
    assert!(FileRepository::find_by_id(h.state.db.pool(), file_id_one)
        .await
        .unwrap()
        .is_some());
    assert!(FileRepository::find_by_id(h.state.db.pool(), file_id_two)
        .await
        .unwrap()
        .is_some());
    assert!(bucket_path.join(format!("{}/copy.jpg", h.username)).is_file());
}

#[tokio::test]
async fn test_chunked_upload_ownership_and_bucket_permissions() {
    let h = harness().await;
    create_bucket(&h, "owned", true).await;
    let data = sample_data(70_000);

    let session = create_basic_session(&h.app, &h.token, "mine.bin", data.len(), "owned", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    let resp = put_chunk(&h.app, &h.token, &id, 0, &data[..MIN_CHUNK]).await;
    assert_eq!(resp.status(), 200);

    // A second user cannot see, write, complete or cancel the session.
    let (_, _, email2, password2) =
        helpers::create_test_user(&h.state.db, UserRole::User, "pass123").await;
    let token2 = helpers::login_user(&h.app, &email2, &password2).await;
    let resp = get_session(&h.app, &token2, &id).await;
    assert_eq!(resp.status(), 404);
    let resp = put_chunk(&h.app, &token2, &id, 1, &data[MIN_CHUNK..data.len()]).await;
    assert_eq!(resp.status(), 404);
    let resp = complete_session(&h.app, &token2, &id, Some(json!({}))).await;
    assert_eq!(resp.status(), 404);
    let resp = cancel_session(&h.app, &token2, &id).await;
    assert_eq!(resp.status(), 404);

    // The second user has no access to the bucket, so creating a session fails.
    let resp = create_session(
        &h.app,
        &token2,
        json!({
            "name": "nope.bin",
            "size": data.len(),
            "bucket": "owned",
            "chunk_size": MIN_CHUNK,
        }),
    )
    .await;
    assert_eq!(resp.status(), 403);

    // Unauthenticated requests are rejected.
    let request = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/files/uploads/{id}"))
        .body(Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn test_chunked_upload_cancel_and_expired_cleanup() {
    let h = harness().await;
    create_bucket(&h, "clean", true).await;
    let data = sample_data(70_000);

    let session = create_basic_session(&h.app, &h.token, "cancel.bin", data.len(), "clean", "reject").await;
    let id = session["id"].as_str().unwrap().to_string();
    let resp = put_chunk(&h.app, &h.token, &id, 0, &data[..MIN_CHUNK]).await;
    assert_eq!(resp.status(), 200);
    let dir = h.state.config.storage.upload_staging_root().join(&id);
    assert!(dir.exists());

    let resp = cancel_session(&h.app, &h.token, &id).await;
    assert_eq!(resp.status(), 200);
    let resp = get_session(&h.app, &h.token, &id).await;
    assert_eq!(resp.status(), 404);
    assert!(!dir.exists(), "cancel removes staged chunks");
    assert!(UploadSessionRepository::find_by_id(h.state.db.pool(), Uuid::parse_str(&id).unwrap())
        .await
        .unwrap()
        .is_none());

    // Expired sessions are purged with their staging directory.
    let session = create_basic_session(&h.app, &h.token, "stale.bin", data.len(), "clean", "reject").await;
    let stale_id = session["id"].as_str().unwrap().to_string();
    let resp = put_chunk(&h.app, &h.token, &stale_id, 0, &data[..MIN_CHUNK]).await;
    assert_eq!(resp.status(), 200);
    let stale_dir = h.state.config.storage.upload_staging_root().join(&stale_id);
    assert!(stale_dir.exists());

    sqlx::query("UPDATE upload_sessions SET expires_at = $1 WHERE id = $2")
        .bind("2000-01-01T00:00:00Z")
        .bind(&stale_id)
        .execute(h.state.db.pool())
        .await
        .unwrap();

    let removed = cleanup_expired_uploads(&h.state).await.unwrap();
    assert_eq!(removed, 1);
    assert!(!stale_dir.exists());
    let resp = get_session(&h.app, &h.token, &stale_id).await;
    assert_eq!(resp.status(), 404);
    // Uploading another chunk to an expired session is rejected.
    let resp = put_chunk(&h.app, &h.token, &stale_id, 0, &data[..MIN_CHUNK]).await;
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_chunked_upload_quota_folder_and_bot_rules() {
    let h = harness().await;
    let bucket_a = create_bucket(&h, "quota", true).await;
    create_bucket(&h, "other", true).await;
    let data = sample_data(70_000);

    // Quota too small for the declared size fails at session creation.
    sqlx::query("UPDATE users SET storage_quota = 1000 WHERE id = $1")
        .bind(h.user_id.to_string())
        .execute(h.state.db.pool())
        .await
        .unwrap();
    let resp = create_session(
        &h.app,
        &h.token,
        json!({
            "name": "too-big.bin",
            "size": data.len(),
            "bucket": "quota",
            "chunk_size": MIN_CHUNK,
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    sqlx::query("UPDATE users SET storage_quota = 1073741824 WHERE id = $1")
        .bind(h.user_id.to_string())
        .execute(h.state.db.pool())
        .await
        .unwrap();

    // A folder in another bucket is rejected.
    let resp = helpers::json_post_auth(
        &h.app,
        "/api/folders",
        &json!({"name": "docs", "bucket_name": "other"}),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let folder = response_json(resp).await;
    let folder_id = folder["id"].as_str().unwrap().to_string();
    let resp = create_session(
        &h.app,
        &h.token,
        json!({
            "name": "wrong-folder.bin",
            "size": data.len(),
            "bucket": "quota",
            "folder_id": folder_id,
            "chunk_size": MIN_CHUNK,
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let _ = bucket_a;

    // Bots can use the chunked endpoints under /api/bot/* but not /api/*.
    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;
    let resp = helpers::json_post_auth(
        &h.app,
        "/api/admin/bots",
        &json!({
            "user_id": h.user_id.to_string(),
            "name": "chunk-bot",
            "can_upload": true,
            "can_download": true,
            "can_copy": true,
            "can_edit": true,
            "can_delete": true,
            "can_list": true,
        }),
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let bot = response_json(resp).await;
    let bot_key = bot["full_key"].as_str().unwrap().to_string();

    // Bot keys are rejected on the regular namespace.
    let resp = create_session(
        &h.app,
        &bot_key,
        json!({
            "name": "bot-regular.bin",
            "size": data.len(),
            "bucket": "quota",
            "chunk_size": MIN_CHUNK,
        }),
    )
    .await;
    assert_eq!(resp.status(), 403);

    // Bot chunked upload via the bot namespace works end to end.
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/bot/files/uploads")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bot_key}"))
        .body(Body::from(
            json!({
                "name": "bot-file.bin",
                "size": data.len(),
                "bucket": "quota",
                "on_conflict": "reject",
                "chunk_size": MIN_CHUNK,
            })
            .to_string(),
        ))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 200);
    let session = response_json(resp).await;
    let bot_session_id = session["id"].as_str().unwrap().to_string();
    for (index, chunk) in data.chunks(MIN_CHUNK).enumerate() {
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!(
                "/api/bot/files/uploads/{bot_session_id}/chunks/{index}"
            ))
            .header("content-type", "application/octet-stream")
            .header("authorization", format!("Bearer {bot_key}"))
            .body(Body::from(Bytes::from(chunk.to_vec())))
            .unwrap();
        let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
        assert_eq!(resp.status(), 200);
    }
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/bot/files/uploads/{bot_session_id}/complete"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bot_key}"))
        .body(Body::from("{}"))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 200);
    let done = response_json(resp).await;
    assert_eq!(done["file"]["name"], "bot-file.bin");
}

#[tokio::test]
async fn test_admin_upload_limits_apply_immediately() {
    let h = harness().await;
    create_bucket(&h, "limits", true).await;
    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;

    // Defaults are exposed in the admin settings payload.
    let resp = helpers::get_auth(&h.app, "/api/admin/settings", &admin_token).await;
    assert_eq!(resp.status(), 200);
    let settings = response_json(resp).await;
    assert_eq!(
        settings["max_upload_size_mb"],
        h.state.config.storage.max_upload_size_mb
    );
    assert_eq!(
        settings["upload_chunk_size_mb"],
        h.state.config.storage.upload_chunk_size_mb
    );

    // Save both limits from the admin API (as the web UI does).
    let resp = helpers::json_put_auth(
        &h.app,
        "/api/admin/settings",
        &json!({ "key": "max_upload_size_mb", "value": "5" }),
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let resp = helpers::json_put_auth(
        &h.app,
        "/api/admin/settings",
        &json!({ "key": "upload_chunk_size_mb", "value": "1" }),
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);

    let resp = helpers::get_auth(&h.app, "/api/admin/settings", &admin_token).await;
    let settings = response_json(resp).await;
    assert_eq!(settings["max_upload_size_mb"], 5);
    assert_eq!(settings["upload_chunk_size_mb"], 1);

    // The new chunk size is used as the default for new sessions.
    let five_mb = 5 * 1024 * 1024;
    let resp = create_session(
        &h.app,
        &h.token,
        json!({
            "name": "five.bin",
            "size": five_mb,
            "bucket": "limits",
            "on_conflict": "reject",
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let session = response_json(resp).await;
    assert_eq!(session["chunk_size"], 1024 * 1024);
    assert_eq!(session["total_chunks"], 5);
    let session_id = session["id"].as_str().unwrap().to_string();
    let resp = cancel_session(&h.app, &h.token, &session_id).await;
    assert_eq!(resp.status(), 200);

    // The new max size is enforced immediately, without a restart.
    let resp = create_session(
        &h.app,
        &h.token,
        json!({
            "name": "too-large.bin",
            "size": five_mb + 1,
            "bucket": "limits",
            "on_conflict": "reject",
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);

    // Invalid values are rejected and leave the saved limits unchanged.
    for (key, value) in [
        ("max_upload_size_mb", "0"),
        ("max_upload_size_mb", "abc"),
        ("max_upload_size_mb", "999999999"),
        ("upload_chunk_size_mb", "0"),
        ("upload_chunk_size_mb", "2000"),
    ] {
        let resp = helpers::json_put_auth(
            &h.app,
            "/api/admin/settings",
            &json!({ "key": key, "value": value }),
            &admin_token,
        )
        .await;
        assert_eq!(resp.status(), 400, "{key}={value} should be rejected");
    }
    let resp = helpers::get_auth(&h.app, "/api/admin/settings", &admin_token).await;
    let settings = response_json(resp).await;
    assert_eq!(settings["max_upload_size_mb"], 5);
    assert_eq!(settings["upload_chunk_size_mb"], 1);
}

#[tokio::test]
async fn test_single_upload_respects_admin_limit_without_default_body_limit() {
    let h = harness().await;
    create_bucket(&h, "single-limit", true).await;
    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;
    let resp = helpers::json_put_auth(
        &h.app,
        "/api/admin/settings",
        &json!({ "key": "max_upload_size_mb", "value": "3" }),
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);

    // 3 MiB is above axum's default 2 MiB body limit; the upload route must
    // enforce the admin-configured limit itself instead of a startup body cap.
    let data = sample_data(3 * 1024 * 1024);
    let (content_type, body) = multipart_single(&data, "three.bin", "single-limit");
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/files")
        .header("content-type", content_type)
        .header("authorization", format!("Bearer {}", h.token))
        .body(body)
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 200);
    let uploaded = response_json(resp).await;
    assert_eq!(uploaded["file"]["size"], data.len() as u64);

    // One byte over the admin limit is rejected by the streaming handler.
    let too_big = sample_data(3 * 1024 * 1024 + 1);
    let (content_type, body) = multipart_single(&too_big, "too-big.bin", "single-limit");
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/files")
        .header("content-type", content_type)
        .header("authorization", format!("Bearer {}", h.token))
        .body(body)
        .unwrap();
    let resp = tower::ServiceExt::oneshot(h.app.clone(), request).await.unwrap();
    assert_eq!(resp.status(), 400);
}
