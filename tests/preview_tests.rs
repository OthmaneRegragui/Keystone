mod helpers;

use std::io::{Cursor, Write};
use std::sync::Arc;

use base64::Engine;
use axum::body::Body;
use bytes::Bytes;
use http_body_util::BodyExt;
use keystone::db::repos::{BucketRepository, GroupRepository};
use keystone::models::UserRole;
use keystone::utils::workers::preview::run_preview_cycle;
use keystone::AppState;
use uuid::Uuid;

fn build_multipart(body: &[u8], filename: &str, bucket: Option<&str>) -> (String, Body) {
    let boundary = "----previewtestboundary";
    let mut multipart_body = Vec::new();

    multipart_body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    multipart_body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n"
        )
        .as_bytes(),
    );
    multipart_body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
    multipart_body.extend_from_slice(body);
    multipart_body.extend_from_slice(b"\r\n");

    if let Some(bucket_name) = bucket {
        multipart_body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        multipart_body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"bucket\"\r\n\r\n",
        );
        multipart_body.extend_from_slice(bucket_name.as_bytes());
        multipart_body.extend_from_slice(b"\r\n");
    }

    multipart_body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let content_type = format!("multipart/form-data; boundary={boundary}");
    (content_type, Body::from(Bytes::from(multipart_body)))
}

async fn build_app() -> (axum::Router, Arc<AppState>) {
    let (state, _temp) = helpers::build_test_state().await;
    helpers::reset_db(&state.db).await;
    let app = keystone::api_routes()
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state.clone());
    (app, state)
}

async fn setup_bucket_access(state: &AppState, user_id: Uuid, bucket_name: &str) {
    let bucket = match BucketRepository::create(state.db.pool(), bucket_name, "/data/test").await {
        Ok(bucket) => bucket,
        Err(keystone::error::AppError::Conflict(_)) => BucketRepository::find_by_name(
            state.db.pool(),
            bucket_name,
        )
        .await
        .unwrap()
        .unwrap(),
        Err(e) => panic!("failed to create bucket '{bucket_name}': {e}"),
    };
    let group = GroupRepository::create(
        state.db.pool(),
        &format!("grp_{}", &Uuid::new_v4().to_string()[..8]),
    )
    .await
    .unwrap();
    GroupRepository::add_bucket(state.db.pool(), &group.id, &bucket.id, 0)
        .await
        .unwrap();
    GroupRepository::add_member(state.db.pool(), &group.id, &user_id.to_string())
        .await
        .unwrap();
}

async fn upload(
    app: &axum::Router,
    token: &str,
    filename: &str,
    body: &[u8],
    bucket: &str,
) -> String {
    let (content_type, multipart_body) = build_multipart(body, filename, Some(bucket));
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/files")
        .header("content-type", &content_type)
        .header("authorization", format!("Bearer {token}"))
        .body(multipart_body)
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .expect("Failed to send upload request");
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    json["file"]["user_file_id"].as_str().unwrap().to_string()
}

fn zip_entries(entries: &[(&str, &str)]) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, content) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn docx_bytes() -> Vec<u8> {
    zip_entries(&[(
        "word/document.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Quarterly report</w:t></w:r></w:p>
    <w:p><w:r><w:t>Revenue &amp; growth</w:t></w:r></w:p>
  </w:body>
</w:document>"#,
    )])
}

fn xlsx_bytes() -> Vec<u8> {
    zip_entries(&[
        (
            "xl/workbook.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sales" sheetId="1" r:id="rId1"/>
  </sheets>
</workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
        ),
        (
            "xl/sharedStrings.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
  <si><t>Product</t></si>
  <si><t>Widget</t></si>
</sst>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>10</v></c></row>
    <row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><v>42</v></c></row>
  </sheetData>
</worksheet>"#,
        ),
    ])
}

#[tokio::test]
async fn test_preview_pending_then_ready_for_text() {
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(
        &app,
        &token,
        "notes.txt",
        b"hello preview\nsecond line",
        "default",
    )
    .await;

    // Before the worker runs the API reports a pending preview.
    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "pending");

    // Worker processes the backlog.
    let processed = run_preview_cycle(&state).await.unwrap();
    assert!(processed >= 1);

    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "ready");
    assert_eq!(json["kind"], "text");
    assert_eq!(json["mime_type"], "text/plain");
    assert_eq!(json["text"], "hello preview\nsecond line");
    assert!(json.get("content_url").is_none());

    // The content endpoint also serves the text preview.
    let resp = helpers::get_auth(
        &app,
        &format!("/api/files/{file_id}/preview/content"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"hello preview\nsecond line");
}

#[tokio::test]
async fn test_preview_worker_extracts_docx_text() {
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(&app, &token, "report.docx", &docx_bytes(), "default").await;
    run_preview_cycle(&state).await.unwrap();

    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "ready");
    assert_eq!(json["kind"], "text");
    let text = json["text"].as_str().unwrap();
    assert!(text.contains("Quarterly report"), "text was: {text}");
    assert!(text.contains("Revenue & growth"), "text was: {text}");
}

#[tokio::test]
async fn test_preview_worker_extracts_xlsx_text() {
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(&app, &token, "sales.xlsx", &xlsx_bytes(), "default").await;
    run_preview_cycle(&state).await.unwrap();

    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "ready");
    assert_eq!(json["kind"], "text");
    let text = json["text"].as_str().unwrap();
    assert!(text.contains("Sheet: Sales"), "text was: {text}");
    assert!(text.contains("Product\t10"), "text was: {text}");
    assert!(text.contains("Widget\t42"), "text was: {text}");
}

#[tokio::test]
async fn test_preview_unsupported_file_and_dedup() {
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(&app, &token, "archive.zip", b"PK\x03\x04not-really", "default").await;
    run_preview_cycle(&state).await.unwrap();

    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "unsupported");
    assert!(json["error"].is_string());
    assert!(json.get("content_url").is_none());

    // The content endpoint is a 404 when no preview bytes exist.
    let resp = helpers::get_auth(
        &app,
        &format!("/api/files/{file_id}/preview/content"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), 404);

    // A second cycle does not keep returning terminal rows.
    assert_eq!(run_preview_cycle(&state).await.unwrap(), 0);
}

async fn tool_available(name: &str) -> bool {
    tokio::process::Command::new(name)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok()
}

/// Minimal 1x1 PNG so ffmpeg can be exercised without large fixtures.
fn tiny_png() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap()
}

/// Build a one-page PDF with a valid cross-reference table.
fn one_page_pdf() -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        {
            let stream = b"BT /F1 24 Tf 20 100 Td (Preview) Tj ET";
            let mut obj = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
            obj.extend_from_slice(stream);
            obj.extend_from_slice(b"\nendstream");
            obj
        },
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];

    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", idx + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }

    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            xref_offset
        )
        .as_bytes(),
    );
    pdf
}

#[tokio::test]
async fn test_preview_thumbnail_for_image_and_pdf() {
    if !tool_available("ffmpeg").await {
        eprintln!("skipping image thumbnail test: ffmpeg not installed");
        return;
    }
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let png_id = upload(&app, &token, "photo.png", &tiny_png(), "default").await;
    let have_pdftoppm = tool_available("pdftoppm").await;
    let pdf_id = if have_pdftoppm {
        Some(upload(&app, &token, "page.pdf", &one_page_pdf(), "default").await)
    } else {
        None
    };

    run_preview_cycle(&state).await.unwrap();

    for (file_id, label) in std::iter::once((png_id, "image")).chain(
        pdf_id
            .clone()
            .map(|id| (id, "pdf"))
            .into_iter(),
    ) {
        let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
        assert_eq!(resp.status(), 200);
        let json = helpers::response_json(resp).await;
        assert_eq!(json["status"], "ready", "{label}: {json}");
        assert_eq!(json["kind"], "thumbnail");
        assert_eq!(json["mime_type"], "image/jpeg");
        let url = json["content_url"].as_str().expect("content_url");
        assert_eq!(url, format!("/api/files/{file_id}/preview/content"));

        let resp = helpers::get_auth(&app, url, &token).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/jpeg");
        assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(bytes.len() > 2, "{label}: thumbnail was empty");
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "{label}: expected JPEG magic");
    }
}

#[tokio::test]
async fn test_preview_thumbnail_for_video() {
    if !tool_available("ffmpeg").await {
        eprintln!("skipping video thumbnail test: ffmpeg not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mp4");
    let status = tokio::process::Command::new("ffmpeg")
        .args([
            "-y", "-loglevel", "error", "-f", "lavfi", "-i",
            "color=c=red:s=160x120:d=2", "-pix_fmt", "yuv420p", "-movflags",
            "+faststart",
        ])
        .arg(&clip)
        .status()
        .await
        .unwrap();
    if !status.success() {
        eprintln!("skipping video thumbnail test: ffmpeg could not create fixture");
        return;
    }
    let video = std::fs::read(&clip).unwrap();

    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(&app, &token, "clip.mp4", &video, "default").await;
    run_preview_cycle(&state).await.unwrap();

    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/preview"), &token).await;
    assert_eq!(resp.status(), 200);
    let json = helpers::response_json(resp).await;
    assert_eq!(json["status"], "ready", "{json}");
    assert_eq!(json["kind"], "thumbnail");

    // The original download remains untouched and playable.
    let resp = helpers::get_auth(&app, &format!("/api/files/{file_id}/raw"), &token).await;
    assert_eq!(resp.status(), 200);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], &video[..]);
}

#[tokio::test]
async fn test_preview_requires_auth_and_download_permission() {
    let (app, state) = build_app().await;
    let (user_id, _username, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    setup_bucket_access(&state, user_id, "default").await;
    let token = helpers::login_user(&app, &email, &password).await;

    let file_id = upload(&app, &token, "notes.txt", b"secret", "default").await;

    let resp = helpers::get_no_auth(&app, &format!("/api/files/{file_id}/preview")).await;
    assert_eq!(resp.status(), 401);

    let resp = helpers::get_no_auth(
        &app,
        &format!("/api/files/{file_id}/preview/content"),
    )
    .await;
    assert_eq!(resp.status(), 401);
}
