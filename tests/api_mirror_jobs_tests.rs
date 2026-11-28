mod helpers;

use std::sync::Arc;

use keystone::db::repos::BucketRepository;
use keystone::models::UserRole;

async fn setup_admin() -> (axum::Router, String, Arc<keystone::AppState>, tempfile::TempDir) {
    let (state, temp) = helpers::build_test_state().await;
    helpers::reset_db(&state.db).await;
    let app = keystone::api_routes()
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state.clone());
    let (_, _, email, password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "password123").await;
    let token = helpers::login_user(&app, &email, &password).await;
    (app, token, state, temp)
}

#[tokio::test]
async fn test_mirror_job_target_path_is_normalized_and_validated() {
    let (app, token, state, _temp) = setup_admin().await;
    let suffix = &uuid::Uuid::new_v4().to_string()[..8];
    let source = format!("src_{suffix}");
    let target = format!("dst_{suffix}");
    BucketRepository::create(state.db.pool(), &source, "/tmp/src")
        .await
        .unwrap();
    BucketRepository::create(state.db.pool(), &target, "/tmp/dst")
        .await
        .unwrap();

    let body = serde_json::json!({
        "name": "prefixed mirror",
        "source_bucket": source,
        "target_bucket": target,
        "target_path": "./y/",
        "schedule_time": "00:00"
    });
    let resp = helpers::json_post_auth(&app, "/api/admin/mirror-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], "y");
    let id = json["id"].as_str().unwrap();

    let resp = helpers::get_auth(&app, "/api/admin/mirror-jobs", &token).await;
    assert_eq!(resp.status(), 200);
    let jobs = helpers::response_json(resp).await;
    let job = jobs
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"].as_str() == Some(id))
        .unwrap();
    assert_eq!(job["target_path"], "y");

    // Updates overwrite the prefix, normalizing leading '/' and trailing '/'.
    let update = serde_json::json!({
        "name": "prefixed mirror",
        "source_bucket": source,
        "target_bucket": target,
        "target_path": "/a/b/",
        "schedule_time": "01:30",
        "enabled": true,
        "prune": false
    });
    let resp = helpers::json_put_auth(
        &app,
        &format!("/api/admin/mirror-jobs/{id}"),
        &update,
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], "a/b");

    // Traversal and empty segments are rejected instead of creating odd folders.
    for bad in ["../escape", "a//b", "./..", "a/./b"] {
        let mut body = body.clone();
        body["name"] = serde_json::json!("invalid path mirror");
        body["target_path"] = serde_json::json!(bad);
        let resp = helpers::json_post_auth(&app, "/api/admin/mirror-jobs", &body, &token).await;
        assert_eq!(resp.status(), 422, "path '{bad}' should be rejected");
    }

    // Omitting the field keeps the legacy behaviour (mirror to the root).
    let mut body = body.clone();
    body["name"] = serde_json::json!("root mirror");
    body.as_object_mut().unwrap().remove("target_path");
    let resp = helpers::json_post_auth(&app, "/api/admin/mirror-jobs", &body, &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["target_path"], "");
}
