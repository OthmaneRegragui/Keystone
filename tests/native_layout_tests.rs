//! End-to-end tests for the per-bucket physical storage layout.
//!
//! Native buckets store every upload at `<username>/<folder path>/<file name>`
//! below the bucket root and never deduplicate; BLAKE3 buckets keep the
//! content-addressed sharded layout. These tests drive the HTTP API and assert
//! against both the database and the on-disk tree.

mod helpers;

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use keystone::db::repos::{BucketRepository, FileRepository, GroupRepository};
use keystone::models::UserRole;
use keystone::AppState;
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

/// Create a bucket through the admin API (so the backend is registered at a
/// throwaway path) and grant `user_id` upload access via a group.
async fn create_bucket(h: &Harness, name: &str, use_blake3: bool) -> PathBuf {
    let (_, _, email, password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &email, &password).await;

    let path = h.temp.path().join(format!("{name}_dir"));
    let body = serde_json::json!({
        "name": name,
        "path": path.to_string_lossy(),
        "use_blake3": use_blake3,
    });
    let resp = helpers::json_post_auth(&h.app, "/api/admin/buckets", &body, &admin_token).await;
    assert_eq!(resp.status(), 200, "bucket creation failed");
    let json = helpers::response_json(resp).await;
    assert_eq!(json["use_blake3"], use_blake3);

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

fn multipart(
    body: &[u8],
    filename: &str,
    bucket: &str,
    folder_id: Option<&str>,
    overwrite: bool,
    on_conflict: Option<&str>,
) -> (String, Body) {
    let boundary = "----nativelayoutboundary";
    let mut out = Vec::new();

    if let Some(folder_id) = folder_id {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"folder_id\"\r\n\r\n");
        out.extend_from_slice(folder_id.as_bytes());
        out.extend_from_slice(b"\r\n");
    }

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

    if overwrite {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"overwrite\"\r\n\r\n");
        out.extend_from_slice(b"true\r\n");
    }

    if let Some(mode) = on_conflict {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"on_conflict\"\r\n\r\n");
        out.extend_from_slice(mode.as_bytes());
        out.extend_from_slice(b"\r\n");
    }

    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (
        format!("multipart/form-data; boundary={boundary}"),
        Body::from(Bytes::from(out)),
    )
}

async fn upload(
    h: &Harness,
    bucket: &str,
    filename: &str,
    folder_id: Option<&str>,
    content: &[u8],
    overwrite: bool,
    on_conflict: Option<&str>,
) -> axum::http::Response<Body> {
    let (content_type, body) = multipart(
        content,
        filename,
        bucket,
        folder_id,
        overwrite,
        on_conflict,
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/files")
        .header("content-type", content_type)
        .header("authorization", format!("Bearer {}", h.token))
        .body(body)
        .unwrap();
    tower::ServiceExt::oneshot(h.app.clone(), request)
        .await
        .expect("upload request")
}

async fn json_post_authed(
    h: &Harness,
    uri: &str,
    body: &serde_json::Value,
) -> axum::http::Response<Body> {
    helpers::json_post_auth(&h.app, uri, body, &h.token).await
}

async fn create_folder(h: &Harness, bucket: &str, name: &str, parent: Option<Uuid>) -> Uuid {
    let body = serde_json::json!({
        "name": name,
        "bucket_name": bucket,
        "parent_id": parent,
    });
    let resp = json_post_authed(h, "/api/folders", &body).await;
    assert_eq!(resp.status(), 200, "folder creation failed");
    let json = helpers::response_json(resp).await;
    Uuid::parse_str(json["id"].as_str().unwrap()).unwrap()
}

fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", &Uuid::new_v4().to_string()[..8])
}

#[tokio::test]
async fn native_upload_mirrors_file_manager_and_skips_dedup() {
    let h = harness().await;
    let bucket = unique("native");
    let root = create_bucket(&h, &bucket, false).await;

    let docs = create_folder(&h, &bucket, "docs", None).await;
    let docs_str = docs.to_string();

    let resp = upload(
        &h,
        &bucket,
        "report.txt",
        Some(&docs_str),
        b"hello world",
        false,
        None,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["duplicate"], false);

    let on_disk = root.join(&h.username).join("docs").join("report.txt");
    assert!(
        on_disk.is_file(),
        "expected native upload at {}",
        on_disk.display()
    );
    assert_eq!(std::fs::read(&on_disk).unwrap(), b"hello world");

    // The same bytes under a different name are a separate physical file: the
    // native layout never deduplicates.
    let resp = upload(&h, &bucket, "copy.txt", None, b"hello world", false, None).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["duplicate"], false);
    assert!(root.join(&h.username).join("copy.txt").is_file());

    let native_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM files WHERE storage_layout = 'native'")
            .fetch_one(h.state.db.pool())
            .await
            .unwrap();
    assert_eq!(native_rows, 2);

    // Native rows must never satisfy a dedup hash lookup.
    let hash = json["file"]["hash"].as_str().unwrap();
    assert!(FileRepository::find_by_hash(h.state.db.pool(), hash)
        .await
        .unwrap()
        .is_none());

    // Admin listing exposes the layout so the UI can badge the bucket.
    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;
    let resp = helpers::get_auth(&h.app, "/api/admin/buckets", &admin_token).await;
    let list = helpers::response_json(resp).await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == bucket.as_str())
        .expect("bucket in admin list");
    assert_eq!(row["use_blake3"], false);
}

#[tokio::test]
async fn native_upload_conflicts_then_overwrites() {
    let h = harness().await;
    let bucket = unique("native");
    let root = create_bucket(&h, &bucket, false).await;
    let path = root.join(&h.username).join("a.txt");

    let resp = upload(&h, &bucket, "a.txt", None, b"version one", false, None).await;
    assert_eq!(resp.status(), 200);
    let id = {
        let json = helpers::response_json(resp).await;
        json["file"]["user_file_id"].as_str().unwrap().to_string()
    };
    assert_eq!(std::fs::read(&path).unwrap(), b"version one");

    // API default: the duplicate name is auto-renamed and the original blob is
    // left untouched.
    let resp = upload(&h, &bucket, "a.txt", None, b"version two", false, None).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["file"]["name"], "a (2).txt");
    assert_eq!(std::fs::read(&path).unwrap(), b"version one");
    assert_eq!(
        std::fs::read(root.join(&h.username).join("a (2).txt")).unwrap(),
        b"version two"
    );

    // An interactive client can ask for a hard conflict instead.
    let resp = upload(
        &h,
        &bucket,
        "a.txt",
        None,
        b"version three",
        false,
        Some("reject"),
    )
    .await;
    assert_eq!(resp.status(), 409);
    assert_eq!(std::fs::read(&path).unwrap(), b"version one");

    // Overwrite replaces the bytes in place.
    let resp = upload(&h, &bucket, "a.txt", None, b"version two", true, None).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(std::fs::read(&path).unwrap(), b"version two");

    // Renaming re-keys the blob on disk.
    let body = serde_json::json!({ "name": "b.txt" });
    let resp = json_post_authed(&h, &format!("/api/files/{id}/rename"), &body).await;
    assert_eq!(resp.status(), 200);
    let renamed = root.join(&h.username).join("b.txt");
    assert!(renamed.is_file());
    assert!(!path.exists());
    assert_eq!(std::fs::read(&renamed).unwrap(), b"version two");
}

#[tokio::test]
async fn native_folder_rename_and_move_rekey_subtree() {
    let h = harness().await;
    let bucket = unique("native");
    let root = create_bucket(&h, &bucket, false).await;

    let docs = create_folder(&h, &bucket, "docs", None).await;
    let resp = upload(
        &h,
        &bucket,
        "deep.txt",
        Some(&docs.to_string()),
        b"nested",
        false,
        None,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(root.join(&h.username).join("docs/deep.txt").is_file());

    // Rename the folder: the file follows its directory.
    let body = serde_json::json!({ "name": "notes" });
    let resp = json_post_authed(&h, &format!("/api/folders/{docs}/rename"), &body).await;
    assert_eq!(resp.status(), 200);
    assert!(root.join(&h.username).join("notes/deep.txt").is_file());
    assert!(!root.join(&h.username).join("docs/deep.txt").exists());

    // Move the folder under another folder.
    let archive = create_folder(&h, &bucket, "archive", None).await;
    let body = serde_json::json!({ "folder_id": archive });
    let resp = json_post_authed(&h, &format!("/api/folders/{docs}/move"), &body).await;
    assert_eq!(resp.status(), 200);
    assert!(root
        .join(&h.username)
        .join("archive/notes/deep.txt")
        .is_file());
    assert!(!root.join(&h.username).join("notes/deep.txt").exists());
}

#[tokio::test]
async fn mirror_jobs_reject_native_buckets() {
    let h = harness().await;
    let native = unique("native");
    let blake3 = unique("blake3");
    create_bucket(&h, &native, false).await;
    create_bucket(&h, &blake3, true).await;

    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;

    let body = serde_json::json!({
        "name": "nightly",
        "source_bucket": blake3,
        "target_bucket": native,
        "schedule_time": "03:00",
        "enabled": false,
        "prune": false,
    });
    let resp = helpers::json_post_auth(&h.app, "/api/admin/mirror-jobs", &body, &admin_token).await;
    assert_eq!(resp.status(), 422);
}

#[tokio::test]
async fn native_permanent_delete_removes_blob_and_empty_dirs() {
    let h = harness().await;
    let bucket = unique("native");
    let root = create_bucket(&h, &bucket, false).await;
    let docs = create_folder(&h, &bucket, "docs", None).await;
    let docs_str = docs.to_string();
    let blob = root.join(&h.username).join("docs").join("trash-me.txt");

    let resp = upload(
        &h,
        &bucket,
        "trash-me.txt",
        Some(&docs_str),
        b"bye",
        false,
        None,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let (user_file_id, file_id) = {
        let json = helpers::response_json(resp).await;
        (
            json["file"]["user_file_id"].as_str().unwrap().to_string(),
            json["file"]["id"].as_str().unwrap().to_string(),
        )
    };
    assert!(blob.is_file());

    // Soft delete moves the reference to the trash; the blob stays because the
    // physical file is still referenced (so restore keeps working).
    let resp = helpers::delete_auth(
        &h.app,
        &format!("/api/files/{user_file_id}"),
        &serde_json::json!({}),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(blob.is_file());

    // Permanent delete drops the last reference. Native buckets mirror the file
    // manager on disk, so the blob and the now-empty folder chain go with it
    // immediately instead of waiting for the GC.
    let resp = helpers::delete_auth(
        &h.app,
        &format!("/api/trash/file/{user_file_id}"),
        &serde_json::json!({}),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(!blob.exists(), "permanent delete must remove the native blob");
    assert!(
        !root.join(&h.username).exists(),
        "empty native folders must be pruned up to the user root"
    );

    let objects: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM storage_objects WHERE file_id = $1")
            .bind(&file_id)
            .fetch_one(h.state.db.pool())
            .await
            .unwrap();
    assert_eq!(objects, 0, "storage object row must be removed");
    let file_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM files WHERE id = $1")
        .bind(&file_id)
        .fetch_one(h.state.db.pool())
        .await
        .unwrap();
    assert_eq!(file_rows, 0, "physical file row must be removed");
    let tombstones: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_files WHERE id = $1")
        .bind(&user_file_id)
        .fetch_one(h.state.db.pool())
        .await
        .unwrap();
    assert_eq!(tombstones, 0, "tombstone row must be removed");

    // Nothing is left for the admin orphan purge to reclaim.
    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;
    let resp = helpers::delete_auth(
        &h.app,
        "/api/admin/orphaned-files",
        &serde_json::json!({}),
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["deleted"], 0);
    assert_eq!(json["failed"], 0);
}

#[tokio::test]
async fn native_permanent_folder_delete_removes_physical_tree() {
    let h = harness().await;
    let bucket = unique("native");
    let root = create_bucket(&h, &bucket, false).await;

    let docs = create_folder(&h, &bucket, "docs", None).await;
    let docs_str = docs.to_string();
    let nested = create_folder(&h, &bucket, "2026", Some(docs)).await;
    let nested_str = nested.to_string();

    let resp = upload(&h, &bucket, "a.txt", Some(&docs_str), b"one", false, None).await;
    assert_eq!(resp.status(), 200);
    let resp = upload(&h, &bucket, "b.txt", Some(&nested_str), b"two", false, None).await;
    assert_eq!(resp.status(), 200);

    let docs_dir = root.join(&h.username).join("docs");
    assert!(docs_dir.join("a.txt").is_file());
    assert!(docs_dir.join("2026").join("b.txt").is_file());

    // Soft-deleting the folder keeps the bytes for a restore.
    let resp = helpers::delete_auth(
        &h.app,
        &format!("/api/folders/{docs}"),
        &serde_json::json!({}),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(docs_dir.join("a.txt").is_file());

    // Permanently deleting it removes every blob and the whole directory tree.
    let resp = helpers::delete_auth(
        &h.app,
        &format!("/api/trash/folder/{docs}"),
        &serde_json::json!({}),
        &h.token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(!docs_dir.exists(), "native folder tree must be removed");
    assert!(
        !root.join(&h.username).exists(),
        "empty native folders must be pruned up to the user root"
    );

    let objects: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM storage_objects WHERE backend = $1")
            .bind(&bucket)
            .fetch_one(h.state.db.pool())
            .await
            .unwrap();
    assert_eq!(objects, 0);
}

#[tokio::test]
async fn imports_reject_native_buckets() {
    let h = harness().await;
    let native = unique("native");
    let blake3 = unique("blake3");
    create_bucket(&h, &native, false).await;
    create_bucket(&h, &blake3, true).await;

    let (_, _, admin_email, admin_password) =
        helpers::create_test_user(&h.state.db, UserRole::Admin, "adminpass").await;
    let admin_token = helpers::login_user(&h.app, &admin_email, &admin_password).await;

    let payload = serde_json::json!({
        "bucket": native,
        "exported_at": "2026-01-01T00:00:00Z",
        "users": [],
    });
    let resp = helpers::json_post_auth(
        &h.app,
        &format!("/api/admin/buckets/{native}/import-index"),
        &payload,
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 422);
    let json = helpers::response_json(resp).await;
    assert!(
        json["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("native storage layout"),
        "unexpected error body: {json}"
    );

    // The same payload against a BLAKE3 bucket is accepted.
    let payload = serde_json::json!({
        "bucket": blake3,
        "exported_at": "2026-01-01T00:00:00Z",
        "users": [],
    });
    let resp = helpers::json_post_auth(
        &h.app,
        &format!("/api/admin/buckets/{blake3}/import-index"),
        &payload,
        &admin_token,
    )
    .await;
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn blake3_bucket_uses_content_addressed_paths_and_dedups() {
    let h = harness().await;
    let bucket = unique("blake3");
    let root = create_bucket(&h, &bucket, true).await;

    let resp = upload(&h, &bucket, "one.txt", None, b"same bytes", false, None).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["duplicate"], false);
    let hash = json["file"]["hash"].as_str().unwrap().to_string();

    let sharded = root.join(&hash[..2]).join(&hash[2..4]).join(&hash);
    assert!(
        sharded.is_file(),
        "expected BLAKE3 blob at {}",
        sharded.display()
    );

    // Identical content under another name is deduplicated.
    let resp = upload(&h, &bucket, "two.txt", None, b"same bytes", false, None).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["duplicate"], true);
    assert_eq!(json["file"]["hash"], hash.as_str());
    assert!(sharded.is_file());
    assert!(!root.join(&h.username).exists());
}
