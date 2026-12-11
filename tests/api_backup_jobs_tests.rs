mod helpers;

use std::sync::Arc;

use keystone::db::repos::{
    BackupJobRepository, BucketRepository, FileRepository, FolderRepository, GroupRepository,
    UserFileRepository, UserRepository,
};
use keystone::db::rows::{FileRecord, UserFileRecord};
use keystone::models::{UserFile, UserFolder, UserRole, STORAGE_LAYOUT_NATIVE};
use keystone::storage::local::LocalFsBackend;
use uuid::Uuid;

async fn setup() -> (
    axum::Router,
    Arc<keystone::AppState>,
    String,
    tempfile::TempDir,
    Uuid,
) {
    let (state, temp) = helpers::build_test_state().await;
    helpers::reset_db(&state.db).await;
    let app = keystone::api_routes()
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state.clone());
    let (admin_id, _, email, password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "password123").await;
    let token = helpers::login_user(&app, &email, &password).await;
    (app, state, token, temp, admin_id)
}

fn bucket_name(prefix: &str) -> String {
    format!("{prefix}_{}", &Uuid::new_v4().to_string()[..8])
}

/// Create a source/target pair with real local backends and grant `owner_id`
/// upload access to both (the backup owner must be able to write to the target).
async fn create_bucket_pair(
    state: &Arc<keystone::AppState>,
    temp: &tempfile::TempDir,
    owner_id: Uuid,
    target_native: bool,
) -> (String, String, std::path::PathBuf, std::path::PathBuf) {
    let source = bucket_name("src");
    let target = bucket_name("dst");
    let src_dir = temp.path().join(&source);
    let dst_dir = temp.path().join(&target);

    BucketRepository::create(state.db.pool(), &source, src_dir.to_str().unwrap())
        .await
        .unwrap();
    if target_native {
        BucketRepository::create_with_layout(
            state.db.pool(),
            &target,
            dst_dir.to_str().unwrap(),
            STORAGE_LAYOUT_NATIVE,
        )
        .await
        .unwrap();
    } else {
        BucketRepository::create(state.db.pool(), &target, dst_dir.to_str().unwrap())
            .await
            .unwrap();
    }

    let group = GroupRepository::create(
        state.db.pool(),
        &bucket_name("grp"),
    )
    .await
    .unwrap();
    for name in [&source, &target] {
        let bucket = BucketRepository::find_by_name(state.db.pool(), name)
            .await
            .unwrap()
            .unwrap();
        GroupRepository::add_bucket(state.db.pool(), &group.id, &bucket.id, 0)
            .await
            .unwrap();
    }
    GroupRepository::add_member(state.db.pool(), &group.id, &owner_id.to_string())
        .await
        .unwrap();

    {
        let mut storage = state.storage.write().await;
        storage.register(
            source.clone(),
            Arc::new(LocalFsBackend::new(&src_dir).unwrap()),
        );
        storage.register(
            target.clone(),
            Arc::new(LocalFsBackend::new(&dst_dir).unwrap()),
        );
    }

    (source, target, src_dir, dst_dir)
}

/// Add one logical file to the source bucket and write its physical blob.
async fn add_source_file(
    state: &Arc<keystone::AppState>,
    source: &str,
    src_dir: &std::path::Path,
    user_id: Uuid,
    name: &str,
    content: &[u8],
) {
    let hash = blake3::hash(content).to_hex().to_string();
    let stash = src_dir.join("00").join("11").join(&hash);
    std::fs::create_dir_all(stash.parent().unwrap()).unwrap();
    std::fs::write(&stash, content).unwrap();

    let file = FileRepository::create(
        state.db.pool(),
        FileRecord::new(
            hash,
            name.to_string(),
            Some("text/plain".to_string()),
            content.len() as i64,
        ),
    )
    .await
    .unwrap();
    UserFileRepository::create(
        state.db.pool(),
        UserFileRecord::new(
            user_id,
            file.id,
            name.to_string(),
            Some("text/plain".to_string()),
            Some(source.to_string()),
        ),
    )
    .await
    .unwrap();
}

async fn get_job_json(app: &axum::Router, token: &str, id: &str) -> serde_json::Value {
    let resp = helpers::get_auth(app, "/api/admin/backup-jobs", token).await;
    assert_eq!(resp.status(), 200);
    let jobs = helpers::response_json(resp).await;
    jobs.as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"].as_str() == Some(id))
        .cloned()
        .expect("backup job not found in list")
}

async fn body_bytes(resp: axum::http::Response<axum::body::Body>) -> Vec<u8> {
    use http_body_util::BodyExt;
    resp.into_body().collect().await.unwrap().to_bytes().to_vec()
}

/// The dated snapshot folder that contains `path`.
fn run_folder_of(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    parts
        .pop()
        .expect("artifact path has no run folder")
        .to_string()
}

/// Snapshot folders are UTC `YYYY-MM-DD-HH-MM-SS`.
fn assert_run_folder(folder: &str) {
    let bytes = folder.as_bytes();
    assert_eq!(bytes.len(), 19, "unexpected run folder '{folder}'");
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 7 | 10 | 13 | 16) {
            assert_eq!(*b, b'-', "unexpected run folder '{folder}'");
        } else {
            assert!(b.is_ascii_digit(), "unexpected run folder '{folder}'");
        }
    }
}

async fn child_folder(
    state: &Arc<keystone::AppState>,
    user_id: Uuid,
    bucket: &str,
    parent: Option<Uuid>,
    name: &str,
) -> Option<UserFolder> {
    FolderRepository::list_children(state.db.pool(), user_id, bucket, parent)
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.name == name)
}

async fn snapshot_folders(
    state: &Arc<keystone::AppState>,
    user_id: Uuid,
    bucket: &str,
    base: Uuid,
) -> Vec<UserFolder> {
    let mut folders =
        FolderRepository::list_children(state.db.pool(), user_id, bucket, Some(base))
            .await
            .unwrap();
    folders.sort_by_key(|f| f.created_at);
    folders
}

async fn folder_file_names(
    state: &Arc<keystone::AppState>,
    user_id: Uuid,
    bucket: &str,
    folder_id: Uuid,
) -> Vec<String> {
    let mut files: Vec<UserFile> = UserFileRepository::list_by_user(
        state.db.pool(),
        user_id,
        0,
        200,
        None,
        Some(bucket),
        Some(folder_id),
        None,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|(uf, _, _, _)| uf)
    .collect();
    let mut names: Vec<String> = files.drain(..).map(|f| f.original_name).collect();
    names.sort();
    names
}

async fn run_job(state: &Arc<keystone::AppState>, id: Uuid) {
    let job = BackupJobRepository::find_by_id(state.db.pool(), id)
        .await
        .unwrap()
        .unwrap();
    keystone::utils::workers::backup::execute_claimed_job(state, job).await;
}

#[tokio::test]
async fn backup_job_create_normalizes_path_and_validates() {
    let (app, state, token, temp, admin_id) = setup().await;
    let (source, target, _src, _dst) = create_bucket_pair(&state, &temp, admin_id, false).await;

    let body = serde_json::json!({
        "name": "nightly",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "./backup-b1/",
        "schedule_time": "02:30"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], "backup-b1");
    assert_eq!(json["owner_user_id"], admin_id.to_string());
    assert_eq!(json["include_index"], true);
    assert_eq!(json["include_zip"], true);
    assert_eq!(json["skip_unchanged"], true);
    let id = json["id"].as_str().unwrap().to_string();

    // The owners endpoint lists users with upload access to the bucket.
    let resp = helpers::get_auth(
        &app,
        &format!("/api/admin/backup-jobs/owners?bucket={target}"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let owners = helpers::response_json(resp).await;
    assert!(owners
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["id"].as_str() == Some(&admin_id.to_string())));

    // An omitted path gets a sensible per-source default instead of the root.
    let mut defaulted = body.clone();
    defaulted["name"] = serde_json::json!("default path");
    defaulted.as_object_mut().unwrap().remove("target_path");
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &defaulted, &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], format!("backup-{source}"));

    // Source and target must differ.
    let mut same = body.clone();
    same["name"] = serde_json::json!("same bucket");
    same["target_bucket"] = serde_json::json!(source);
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &same, &token).await;
    assert_eq!(resp.status(), 422);

    // At least one artifact kind is required.
    let mut empty = body.clone();
    empty["name"] = serde_json::json!("nothing");
    empty["include_index"] = serde_json::json!(false);
    empty["include_zip"] = serde_json::json!(false);
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &empty, &token).await;
    assert_eq!(resp.status(), 422);

    // An owner is required and must be able to upload to the target bucket.
    let mut no_owner = body.clone();
    no_owner["name"] = serde_json::json!("no owner");
    no_owner.as_object_mut().unwrap().remove("owner_user_id");
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &no_owner, &token).await;
    assert_eq!(resp.status(), 422);

    let (outsider_id, _, _, _) =
        helpers::create_test_user(&state.db, UserRole::User, "password123").await;
    let mut outsider = body.clone();
    outsider["name"] = serde_json::json!("outsider");
    outsider["owner_user_id"] = serde_json::json!(outsider_id.to_string());
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &outsider, &token).await;
    assert_eq!(resp.status(), 422);

    // Traversal and empty segments are rejected.
    for bad in ["../escape", "a//b", "./..", "a/./b"] {
        let mut invalid = body.clone();
        invalid["name"] = serde_json::json!("bad path");
        invalid["target_path"] = serde_json::json!(bad);
        let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &invalid, &token).await;
        assert_eq!(resp.status(), 422, "path '{bad}' should be rejected");
    }

    // Update normalizes the path and can disable a kind.
    let update = serde_json::json!({
        "name": "nightly",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "/archives/2026/",
        "include_index": false,
        "include_zip": true,
        "skip_unchanged": false,
        "schedule_time": "03:00",
        "enabled": true
    });
    let resp = helpers::json_put_auth(
        &app,
        &format!("/api/admin/backup-jobs/{id}"),
        &update,
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], "archives/2026");
    assert_eq!(json["include_index"], false);
    assert_eq!(json["skip_unchanged"], false);

    // Delete removes it.
    let resp = helpers::delete_auth(
        &app,
        &format!("/api/admin/backup-jobs/{id}"),
        &serde_json::json!({}),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(BackupJobRepository::find_by_id(state.db.pool(), Uuid::parse_str(&id).unwrap())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn backup_job_run_now_executes_and_clears_running() {
    let (app, state, token, temp, admin_id) = setup().await;
    let (source, target, src_dir, _dst) =
        create_bucket_pair(&state, &temp, admin_id, false).await;
    add_source_file(&state, &source, &src_dir, admin_id, "run-now.txt", b"run now").await;

    let body = serde_json::json!({
        "name": "run now",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "./backup-b1/",
        "schedule_time": "02:30"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let id = helpers::response_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let job_id = Uuid::parse_str(&id).unwrap();

    // "Run now" claims the job synchronously and executes it in the
    // background, so the UI can disable the controls immediately.
    let resp = helpers::json_post_auth(
        &app,
        &format!("/api/admin/backup-jobs/{id}/run"),
        &serde_json::json!({}),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let started = helpers::response_json(resp).await;
    assert_eq!(started["id"], id.as_str());

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let job = BackupJobRepository::find_by_id(state.db.pool(), job_id)
            .await
            .unwrap()
            .unwrap();
        if !job.running {
            assert_eq!(job.last_status.as_deref(), Some("success"));
            assert!(job.index_path.is_some());
            assert!(job.zip_path.is_some());
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "immediate backup run did not finish in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // The table sees the results through the regular list endpoint.
    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["running"], false);
    assert_eq!(json["last_status"], "success");
}

#[tokio::test]
async fn backup_job_writes_snapshot_files_and_skips_unchanged() {
    let (app, state, token, temp, admin_id) = setup().await;
    let (source, target, src_dir, dst_dir) =
        create_bucket_pair(&state, &temp, admin_id, false).await;
    add_source_file(&state, &source, &src_dir, admin_id, "hello.txt", b"hello backup").await;

    let body = serde_json::json!({
        "name": "nightly",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "./backup-b1/",
        "schedule_time": "02:30"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    let id = json["id"].as_str().unwrap().to_string();
    let job_id = Uuid::parse_str(&id).unwrap();

    // First run: both artifacts are written as files in a dated folder inside
    // the owner's file manager.
    run_job(&state, job_id).await;

    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "success");
    assert_eq!(json["last_files_count"], 1);
    assert_eq!(json["owner_user_id"], admin_id.to_string());
    let index_path = json["index_path"].as_str().unwrap().to_string();
    let zip_path = json["zip_path"].as_str().unwrap().to_string();
    assert!(dst_dir.join(&index_path).is_file(), "index blob missing");
    assert!(dst_dir.join(&zip_path).is_file(), "zip blob missing");

    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dst_dir.join(&index_path)).unwrap()).unwrap();
    assert_eq!(index["bucket"], source);
    assert_eq!(index["users"][0]["files"][0]["name"], "hello.txt");

    let zip_bytes = std::fs::read(dst_dir.join(&zip_path)).unwrap();
    let archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    assert!(archive.len() >= 1);

    // The file manager shows `backup-b1/<timestamp>/<artifacts>` for the owner.
    let base = child_folder(&state, admin_id, &target, None, "backup-b1")
        .await
        .expect("base folder missing");
    let folders = snapshot_folders(&state, admin_id, &target, base.id).await;
    assert_eq!(folders.len(), 1);
    let run_folder = &folders[0];
    assert_run_folder(&run_folder.name);
    let names = folder_file_names(&state, admin_id, &target, run_folder.id).await;
    assert_eq!(
        names,
        vec![
            format!("{source}-index.json"),
            format!("{source}.zip"),
        ]
    );

    // Downloads stream the stored artifacts back.
    let resp = helpers::get_auth(
        &app,
        &format!("/api/admin/backup-jobs/{id}/artifacts/index"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let bytes = body_bytes(resp).await;
    let downloaded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(downloaded["bucket"], source);

    let resp = helpers::get_auth(
        &app,
        &format!("/api/admin/backup-jobs/{id}/artifacts/zip"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let bytes = body_bytes(resp).await;
    assert!(bytes.starts_with(b"PK"), "downloaded ZIP has no local header");

    // Second run with no changes: skipped, the same snapshot is kept and no new
    // dated folder appears.
    let before = std::fs::read(dst_dir.join(&index_path)).unwrap();
    run_job(&state, job_id).await;
    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "skipped");
    assert_eq!(json["index_path"].as_str().unwrap(), index_path);
    assert_eq!(std::fs::read(dst_dir.join(&index_path)).unwrap(), before);
    assert_eq!(
        snapshot_folders(&state, admin_id, &target, base.id).await.len(),
        1
    );

    // A new file changes the fingerprint, so the next run adds a second dated
    // snapshot and leaves the first one intact. Wait long enough that the run
    // folder (second resolution) is guaranteed to differ.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    add_source_file(&state, &source, &src_dir, admin_id, "second.txt", b"more data").await;
    run_job(&state, job_id).await;
    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "success");
    assert_eq!(json["last_files_count"], 2);

    let new_index_path = json["index_path"].as_str().unwrap().to_string();
    assert_ne!(new_index_path, index_path);
    assert!(dst_dir.join(&new_index_path).is_file());

    let folders = snapshot_folders(&state, admin_id, &target, base.id).await;
    assert_eq!(folders.len(), 2);
    let new_folder = folders
        .iter()
        .find(|f| f.id != run_folder.id)
        .expect("new snapshot folder missing");
    assert_run_folder(&new_folder.name);
    let names = folder_file_names(&state, admin_id, &target, new_folder.id).await;
    assert_eq!(
        names,
        vec![
            format!("{source}-index.json"),
            format!("{source}.zip"),
        ]
    );

    // The previous snapshot's physical blob stays untouched.
    assert_eq!(std::fs::read(dst_dir.join(&index_path)).unwrap(), before);

    // Deleting the latest snapshot from the file manager invalidates the skip:
    // the job must not keep pointing at a file the owner cannot see.
    let current_index_file = UserFileRepository::list_by_user(
        state.db.pool(),
        admin_id,
        0,
        200,
        None,
        Some(&target),
        Some(new_folder.id),
        None,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|(uf, _, _, _)| uf)
    .find(|f| f.original_name == format!("{source}-index.json"))
    .expect("index file missing from the latest snapshot");
    UserFileRepository::delete(state.db.pool(), current_index_file.id)
        .await
        .unwrap();

    run_job(&state, job_id).await;
    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "success");
    assert_ne!(json["index_path"].as_str().unwrap(), new_index_path);
    assert_eq!(
        snapshot_folders(&state, admin_id, &target, base.id).await.len(),
        3
    );
}

#[tokio::test]
async fn backup_job_can_write_only_the_index() {
    let (app, state, token, temp, admin_id) = setup().await;
    let (source, target, src_dir, dst_dir) =
        create_bucket_pair(&state, &temp, admin_id, false).await;
    add_source_file(&state, &source, &src_dir, admin_id, "only.txt", b"index only").await;

    let body = serde_json::json!({
        "name": "index only",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "backups",
        "include_index": true,
        "include_zip": false,
        "schedule_time": "00:00"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let id = helpers::response_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    run_job(&state, Uuid::parse_str(&id).unwrap()).await;

    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "success");
    let index_path = json["index_path"].as_str().unwrap().to_string();
    assert!(json["zip_path"].is_null());
    assert!(dst_dir.join(&index_path).is_file());

    let base = child_folder(&state, admin_id, &target, None, "backups")
        .await
        .expect("base folder missing");
    let folders = snapshot_folders(&state, admin_id, &target, base.id).await;
    assert_eq!(folders.len(), 1);
    let names = folder_file_names(&state, admin_id, &target, folders[0].id).await;
    assert_eq!(names, vec![format!("{source}-index.json")]);
}

#[tokio::test]
async fn backup_job_writes_native_target_at_readable_paths() {
    let (app, state, token, temp, admin_id) = setup().await;
    let (source, target, src_dir, dst_dir) =
        create_bucket_pair(&state, &temp, admin_id, true).await;
    add_source_file(&state, &source, &src_dir, admin_id, "native.txt", b"native target").await;

    let username = UserRepository::find_by_id(state.db.pool(), admin_id)
        .await
        .unwrap()
        .unwrap()
        .username;

    let body = serde_json::json!({
        "name": "native snapshot",
        "source_bucket": source,
        "target_bucket": target,
        "owner_user_id": admin_id.to_string(),
        "target_path": "./backup-b1/",
        "schedule_time": "04:00"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/backup-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let id = helpers::response_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    run_job(&state, Uuid::parse_str(&id).unwrap()).await;

    let json = get_job_json(&app, &token, &id).await;
    assert_eq!(json["last_status"], "success");
    let index_path = json["index_path"].as_str().unwrap().to_string();
    let zip_path = json["zip_path"].as_str().unwrap().to_string();

    // Native buckets store the snapshot at its human-readable path.
    assert!(index_path.starts_with(&format!("{username}/backup-b1/")));
    assert!(index_path.ends_with(&format!("/{source}-index.json")));
    assert!(zip_path.starts_with(&format!("{username}/backup-b1/")));
    assert!(dst_dir.join(&index_path).is_file());
    assert!(dst_dir.join(&zip_path).is_file());

    let base = child_folder(&state, admin_id, &target, None, "backup-b1")
        .await
        .expect("base folder missing");
    let folders = snapshot_folders(&state, admin_id, &target, base.id).await;
    assert_eq!(folders.len(), 1);
    assert_run_folder(&folders[0].name);
    let names = folder_file_names(&state, admin_id, &target, folders[0].id).await;
    assert_eq!(
        names,
        vec![
            format!("{source}-index.json"),
            format!("{source}.zip"),
        ]
    );
}
