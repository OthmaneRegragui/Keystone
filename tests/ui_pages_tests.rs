mod helpers;

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Router;
use http_body_util::BodyExt;
use keystone::db::repos::{AdminSettingRepository, UserRepository};
use keystone::error::AppResult;
use keystone::models::UserRole;
use keystone::utils::auth::session::REFRESH_COOKIE_NAME;
use keystone::AppState;
use uuid::Uuid;

// ── Embedded HTML (mirrors main.rs include_str! constants) ──────────────────

const DASHBOARD_HTML: &str = include_str!("../src/static/dashboard.html");
const FILES_HTML: &str = include_str!("../src/static/files.html");
const ACCOUNT_HTML: &str = include_str!("../src/static/account.html");
const ADMIN_HTML: &str = include_str!("../src/static/admin.html");
const LOGIN_HTML: &str = include_str!("../src/static/login.html");
const REGISTER_HTML: &str = include_str!("../src/static/register.html");
const SETUP_HTML: &str = include_str!("../src/static/setup.html");
const DOCS_HTML: &str = include_str!("../src/static/docs.html");
const ORPHANS_HTML: &str = include_str!("../src/static/orphans.html");
const BOTS_HTML: &str = include_str!("../src/static/bots.html");
const SIDEBAR_HTML: &str = include_str!("../src/static/_sidebar.html");

const KEYSTONE_VERSION: &str = env!("CARGO_PKG_VERSION");

fn versioned(html: &str) -> String {
    html.replace("__KEYSTONE_VERSION__", KEYSTONE_VERSION)
}

struct HtmlResponse(String);

impl IntoResponse for HtmlResponse {
    fn into_response(self) -> Response {
        axum::response::Html(self.0).into_response()
    }
}

/// Serve an admin-only page. The caller must prove an admin identity either
/// through the Bearer JWT (Authorization header) or the httpOnly refresh
/// session cookie — both are resolved to a user id and the role is re-checked
/// against the live database row before any HTML is served. Anonymous callers
/// get 401 and authenticated non-admins get 403. Mirrors main.rs admin_page().
async fn admin_page(headers: HeaderMap, state: &Arc<AppState>, html: &str) -> Response {
    match admin_identity(&headers, state).await {
        Ok(AdminGate::Admin) => HtmlResponse(versioned(html)).into_response(),
        Ok(AdminGate::Forbidden) => (StatusCode::FORBIDDEN, "Forbidden").into_response(),
        Ok(AdminGate::Unauthenticated) => {
            (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

enum AdminGate {
    Admin,
    Forbidden,
    Unauthenticated,
}

/// Resolve a request to an admin identity: validate the credential (JWT or
/// refresh cookie), then read the role from the `users` table rather than
/// from the token. Mirrors main.rs admin_identity().
async fn admin_identity(headers: &HeaderMap, state: &Arc<AppState>) -> AppResult<AdminGate> {
    let user_id: Uuid = if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let (scheme, token) = auth.split_once(' ').unwrap_or(("", auth));
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
            return Ok(AdminGate::Unauthenticated);
        }
        match state.jwt_service.validate_token(token) {
            Ok(claims) => match Uuid::parse_str(&claims.sub) {
                Ok(id) => id,
                Err(_) => return Ok(AdminGate::Unauthenticated),
            },
            Err(_) => return Ok(AdminGate::Unauthenticated),
        }
    } else if let Some(cookie) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_refresh_cookie)
    {
        match state.session_service.validate_refresh_token(&cookie).await {
            Ok(token) => token.user_id,
            Err(_) => return Ok(AdminGate::Unauthenticated),
        }
    } else {
        return Ok(AdminGate::Unauthenticated);
    };

    match UserRepository::find_by_id(state.db.pool(), user_id).await? {
        Some(user) if user.role == UserRole::Admin => Ok(AdminGate::Admin),
        Some(_) => Ok(AdminGate::Forbidden),
        None => Ok(AdminGate::Unauthenticated),
    }
}

/// Pull the refresh-session cookie value, if present, out of a `Cookie` header.
fn parse_refresh_cookie(header: &str) -> Option<String> {
    header.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(REFRESH_COOKIE_NAME)
            .and_then(|rest| rest.strip_prefix('='))
            .map(str::to_owned)
    })
}

/// Build a full app with API routes + UI fallback (mirrors main.rs structure).
async fn build_full_app() -> (Router, Arc<AppState>) {
    let (state, _temp) = helpers::build_test_state().await;
    helpers::reset_db(&state.db).await;
    (build_app_with_state(state.clone()).await, state)
}

/// Same router as [`build_full_app`] but around a caller-provided state, so a
/// test can exercise page rendering under a non-default configuration.
async fn build_app_with_state(state: Arc<AppState>) -> Router {
    let state_for_fallback = state.clone();
    keystone::api_routes()
        .fallback(move |uri: axum::http::Uri, headers: HeaderMap| {
            let state = state_for_fallback.clone();
            async move { ui_fallback(uri, headers, state).await }
        })
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state)
}

async fn ui_fallback(uri: axum::http::Uri, headers: HeaderMap, state: Arc<AppState>) -> Response {
    let path = uri.path();

    let has_users = UserRepository::count(state.db.pool())
        .await
        .map(|c| c > 0)
        .unwrap_or(false);

    if !has_users
        && path != "/setup"
        && path != "/auth/login"
        && path != "/login"
        && path != "/auth/register"
        && path != "/register"
    {
        return Redirect::to("/setup").into_response();
    }

    match path {
        "/auth/login" | "/login" => {
            // Mirrors main.rs: the captcha site key is substituted at serve time.
            // main.rs additionally JS-escapes it before substituting.
            let site_key = state
                .captcha_service
                .site_key(state.db.pool())
                .await
                .unwrap_or_default();
            let html = LOGIN_HTML.replace("__TURNSTILE_SITE_KEY__", &site_key);
            HtmlResponse(versioned(&html)).into_response()
        }
        "/auth/register" | "/register" => {
            let blocked = AdminSettingRepository::get_bool(state.db.pool(), "block_registrations")
                .await
                .unwrap_or(true);
            if blocked {
                Redirect::to("/login").into_response()
            } else {
                HtmlResponse(versioned(REGISTER_HTML)).into_response()
            }
        }
        "/setup" => {
            if has_users {
                Redirect::to("/login").into_response()
            } else {
                HtmlResponse(versioned(SETUP_HTML)).into_response()
            }
        }
        "/" | "/dashboard" => HtmlResponse(versioned(DASHBOARD_HTML)).into_response(),
        "/files" => HtmlResponse(versioned(FILES_HTML)).into_response(),
        "/account" => HtmlResponse(versioned(ACCOUNT_HTML)).into_response(),
        "/admin" => HtmlResponse(versioned(ADMIN_HTML)).into_response(),
        "/docs" => admin_page(headers, &state, DOCS_HTML).await,
        "/orphans" => admin_page(headers, &state, ORPHANS_HTML).await,
        "/bots" => HtmlResponse(versioned(BOTS_HTML)).into_response(),
        _ => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

async fn get_page(app: &Router, path: &str) -> (StatusCode, String) {
    let resp = helpers::get_no_auth(app, path).await;
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let body = String::from_utf8(body).unwrap_or_default();
    (status, body)
}

async fn get_page_auth(app: &Router, path: &str, token: &str) -> (StatusCode, String) {
    let resp = helpers::get_auth(app, path, token).await;
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let body = String::from_utf8(body).unwrap_or_default();
    (status, body)
}

/// GET a page carrying only the httpOnly refresh-session cookie — this is how
/// a browser navigation lands on the page after login.
async fn get_page_cookie(app: &Router, path: &str, cookie: &str) -> (StatusCode, String) {
    use axum::body::Body;

    let request = axum::http::Request::builder()
        .method("GET")
        .uri(path)
        .header("cookie", format!("{REFRESH_COOKIE_NAME}={cookie}"))
        .body(Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .expect("Failed to send request");
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, String::from_utf8(body).unwrap_or_default())
}

// ─── Page Rendering Tests ──────────────────────────────────────────────────

#[tokio::test]
async fn test_login_page_renders() {
    let (app, _state) = build_full_app().await;
    let (status, body) = get_page(&app, "/login").await;
    assert_eq!(status, 200);
    assert!(body.contains("login") || body.contains("Login"));
    assert!(body.contains("<form"), "login page should contain a form");
}

#[tokio::test]
async fn test_login_page_alias() {
    // `/auth/login` is the API's POST-only login endpoint; GET on it is 405.
    // The login *page* lives at `/login` (covered by test_login_page_renders).
    let (app, _state) = build_full_app().await;
    let (status, _) = get_page(&app, "/auth/login").await;
    assert_eq!(status, 405);
}

#[tokio::test]
async fn test_register_page_blocked_by_default() {
    let (app, _state) = build_full_app().await;
    let resp = helpers::get_no_auth(&app, "/register").await;
    // axum's `Redirect::to` issues 303 See Other.
    assert_eq!(resp.status(), 303);
    let location = resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(location.contains("/login"));
}

#[tokio::test]
async fn test_register_page_when_unblocked() {
    let (app, state) = build_full_app().await;
    let (_aid, _an, aemail, apw) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let admin_token = helpers::login_user(&app, &aemail, &apw).await;
    helpers::json_put_auth(
        &app,
        "/api/admin/settings",
        &serde_json::json!({ "key": "block_registrations", "value": "false" }),
        &admin_token,
    )
    .await;

    let (status, body) = get_page(&app, "/register").await;
    assert_eq!(status, 200);
    assert!(body.contains("register") || body.contains("Register"));
}

#[tokio::test]
async fn test_dashboard_renders_with_user() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/dashboard").await;
    assert_eq!(status, 200);
    assert!(body.contains("Dashboard") || body.contains("dashboard"));
}

#[tokio::test]
async fn test_dashboard_root_alias() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/").await;
    assert_eq!(status, 200);
    assert!(!body.is_empty());
}

#[tokio::test]
async fn test_files_page_renders() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/files").await;
    assert_eq!(status, 200);
    assert!(body.contains("Files") || body.contains("files"));
}

#[tokio::test]
async fn test_account_page_renders() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/account").await;
    assert_eq!(status, 200);
    assert!(body.contains("Account") || body.contains("account"));
}

#[tokio::test]
async fn test_admin_page_renders() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/admin").await;
    assert_eq!(status, 200);
    assert!(body.contains("Admin") || body.contains("admin"));
}

#[tokio::test]
async fn test_bots_page_renders() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let _token = helpers::login_user(&app, &email, &password).await;

    let (status, body) = get_page(&app, "/bots").await;
    assert_eq!(status, 200);
    assert!(body.contains("Bot") || body.contains("bot"));
}

#[tokio::test]
async fn test_docs_page_no_credentials_unauthorized() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;

    // Anonymous browsers must never be served the admin page shell.
    let (status, _) = get_page(&app, "/docs").await;
    assert_eq!(
        status, 401,
        "docs without credentials must be rejected, got {status}"
    );
}

#[tokio::test]
async fn test_docs_page_non_admin_forbidden() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let user_token = helpers::login_user(&app, &email, &password).await;

    let (status, _) = get_page_auth(&app, "/docs", &user_token).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn test_docs_page_admin_allowed() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, aemail, apw) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let admin_token = helpers::login_user(&app, &aemail, &apw).await;

    let (status, body) = get_page_auth(&app, "/docs", &admin_token).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("API") || body.contains("api") || body.contains("docs") || body.contains("Docs")
    );
}

#[tokio::test]
async fn test_docs_page_admin_via_refresh_cookie_allowed() {
    let (app, state) = build_full_app().await;
    let (uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;

    // Browser navigation after login carries the httpOnly refresh cookie but
    // no Authorization header; the session must be validated server-side.
    let (refresh_token, _row) = state
        .session_service
        .create_refresh_token(uid)
        .await
        .expect("create refresh token");
    let (status, body) = get_page_cookie(&app, "/docs", &refresh_token).await;
    assert_eq!(status, 200, "admin refresh cookie should unlock /docs");
    assert!(
        body.contains("API") || body.contains("api") || body.contains("docs") || body.contains("Docs")
    );
}

#[tokio::test]
async fn test_docs_page_non_admin_via_refresh_cookie_forbidden() {
    let (app, state) = build_full_app().await;
    let (uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;

    let (refresh_token, _row) = state
        .session_service
        .create_refresh_token(uid)
        .await
        .expect("create refresh token");
    let (status, _) = get_page_cookie(&app, "/docs", &refresh_token).await;
    assert_eq!(status, 403, "non-admin refresh cookie must be rejected");
}

#[tokio::test]
async fn test_docs_page_stale_admin_jwt_rejected_after_demotion() {
    let (app, state) = build_full_app().await;
    let (admin_a_id, _ua, _aemail, _apw) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let (_admin_b_id, _ub, bemail, bpw) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let admin_b_token = helpers::login_user(&app, &bemail, &bpw).await;

    // Admin A still holds a valid, unexpired JWT claiming role=admin...
    let admin_a_token = helpers::login_user(&app, &_aemail, &_apw).await;
    // ...but admin B demotes A in the database.
    let resp = helpers::json_put_auth(
        &app,
        "/api/admin/users/update",
        &serde_json::json!({ "id": admin_a_id.to_string(), "role": "user" }),
        &admin_b_token,
    )
    .await;
    assert_eq!(resp.status(), 200, "demotion should succeed");

    // The stale JWT must not unlock the page: the role is read from the DB.
    let (status, _) = get_page_auth(&app, "/docs", &admin_a_token).await;
    assert_eq!(status, 403, "demoted admin must lose page access immediately");
}

#[tokio::test]
async fn test_orphans_page_no_credentials_unauthorized() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;

    // Anonymous browsers must never be served the admin page shell.
    let (status, _) = get_page(&app, "/orphans").await;
    assert_eq!(
        status, 401,
        "orphans without credentials must be rejected, got {status}"
    );
}

#[tokio::test]
async fn test_orphans_page_non_admin_forbidden() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, email, password) =
        helpers::create_test_user(&state.db, UserRole::User, "pass123").await;
    let user_token = helpers::login_user(&app, &email, &password).await;

    let (status, _) = get_page_auth(&app, "/orphans", &user_token).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn test_orphans_page_admin_allowed() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, aemail, apw) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;
    let admin_token = helpers::login_user(&app, &aemail, &apw).await;

    let (status, body) = get_page_auth(&app, "/orphans", &admin_token).await;
    assert_eq!(status, 200);
    assert!(body.contains("Orphan") || body.contains("orphan"));
}

#[tokio::test]
async fn test_orphans_page_admin_via_refresh_cookie_allowed() {
    let (app, state) = build_full_app().await;
    let (uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;

    let (refresh_token, _row) = state
        .session_service
        .create_refresh_token(uid)
        .await
        .expect("create refresh token");
    let (status, body) = get_page_cookie(&app, "/orphans", &refresh_token).await;
    assert_eq!(status, 200, "admin refresh cookie should unlock /orphans");
    assert!(body.contains("Orphan") || body.contains("orphan"));
}

#[tokio::test]
async fn test_unknown_page_returns_404() {
    let (app, state) = build_full_app().await;
    let (_uid, _u, _email, _password) =
        helpers::create_test_user(&state.db, UserRole::Admin, "pass123").await;

    let (status, _) = get_page(&app, "/nonexistent-page").await;
    assert_eq!(status, 404);
}

// ─── HTML Structure Tests ──────────────────────────────────────────────────

#[test]
fn test_login_html_has_submit_handler() {
    let html = versioned(LOGIN_HTML);
    // The login page was migrated from Alpine.js to plain JS (the other pages
    // still use Alpine; see the sibling `*_html_has_alpine_directive` tests).
    assert!(
        html.contains("onsubmit=\"submitLogin(event)\""),
        "login page should have a submit handler"
    );
    assert!(
        html.contains("fetch('/auth/login'"),
        "login page should POST credentials to the /auth/login API"
    );
    // Security invariant: the access token goes to localStorage, but the
    // refresh token must only ever live in the server's httpOnly cookie.
    assert!(
        html.contains("localStorage.setItem('token'"),
        "login page should persist the access token for the SPA"
    );
    assert!(
        !html.contains("localStorage.setItem('refresh"),
        "refresh token must never be persisted in JS-accessible storage"
    );
}

#[tokio::test]
async fn test_login_page_hides_captcha_when_not_configured() {
    let (app, state) = build_full_app().await;
    assert!(!state.captcha_service.is_enabled(state.db.pool()).await.unwrap());

    let (status, html) = get_page(&app, "/login").await;
    assert_eq!(status, 200);

    // The placeholder must always be substituted: a literal "__TURNSTILE_SITE_KEY__"
    // reaching the browser would leave the widget permanently disabled.
    assert!(
        !html.contains("__TURNSTILE_SITE_KEY__"),
        "the captcha site key placeholder must be substituted before serving"
    );
    assert!(
        html.contains("var TURNSTILE_SITE_KEY = \"\";"),
        "a disabled captcha should render an empty site key so the widget stays off"
    );
}

#[tokio::test]
async fn test_login_page_renders_captcha_widget_when_configured() {
    let (state, _tmp) =
        helpers::build_test_state_with_captcha(keystone::config::CaptchaConfig {
            turnstile_verify_url: "http://127.0.0.1:9/siteverify".to_string(),
        })
        .await;
    helpers::reset_db(&state.db).await;
    // The keys are admin-managed in the database, exactly as the admin settings
    // screen writes them.
    helpers::enable_captcha(&state, "site-key-abc", "secret-key-xyz", true).await;
    assert!(state.captcha_service.is_enabled(state.db.pool()).await.unwrap());
    let app = build_app_with_state(state.clone()).await;

    let (status, html) = get_page(&app, "/login").await;
    assert_eq!(status, 200);

    assert!(
        !html.contains("__TURNSTILE_SITE_KEY__"),
        "the captcha site key placeholder must be substituted before serving"
    );
    // Only the site key (public by design) reaches the page; the secret must not.
    assert!(
        html.contains("var TURNSTILE_SITE_KEY = \"site-key-abc\";"),
        "the login page should embed the public captcha site key"
    );
    assert!(
        !html.contains("secret-key-xyz"),
        "the captcha secret key must never be served to the browser"
    );
    assert!(
        html.contains("https://challenges.cloudflare.com/turnstile/v0/api.js"),
        "the login page should load the Turnstile script"
    );
    // The widget starts hidden and is only shown once a site key is present, so
    // a default install renders exactly the login form it always did.
    assert!(
        html.contains("id=\"captcha\" style=\"display: none;\""),
        "the captcha container should start hidden"
    );
}

#[test]
fn test_admin_page_captcha_settings_ui() {
    // /admin redirects unauthenticated visitors to the login page, so assert
    // against the served markup directly.
    let html = versioned(ADMIN_HTML);

    // The admin screen manages the keys, so it must post to the captcha
    // settings endpoint rather than the boolean-only /api/admin/settings.
    assert!(
        html.contains("/api/admin/settings/captcha"),
        "the admin page should save captcha keys via the captcha settings endpoint"
    );
    assert!(
        html.contains("captcha_secret_configured"),
        "the admin page should render the secret-configured indicator"
    );
    // The secret input is write-only: it must never be pre-filled from the
    // server, and must not be a text field that shoulder-surfs a secret.
    assert!(
        html.contains("x-model=\"captcha.secretKey\""),
        "the secret field should be bound to the captcha form state"
    );
    assert!(
        html.contains("id=\"captcha-secret-key\" type=\"password\""),
        "the secret input must be a password field"
    );
    assert!(
        html.contains("self.captcha.secretKey = '';"),
        "the secret field must be cleared after saving"
    );
    // The admin toggle and "both keys present" are separate server states, so
    // the UI can warn about a captcha that is switched on but not enforcing.
    assert!(
        html.contains("captcha_status") || html.contains("captcha_configured"),
        "the admin page should distinguish the toggle from key readiness"
    );
}

#[test]
fn test_login_html_captcha_invariants() {
    let html = versioned(LOGIN_HTML);

    assert!(
        html.contains("if (!captcha.enabled) return;"),
        "captcha setup should no-op when no site key is configured"
    );
    // The token must travel with the credentials...
    assert!(
        html.contains("captcha_token: captcha.enabled ? captchaToken() : null"),
        "the login request should carry the captcha token"
    );
    // ...and be re-solved after every rejected attempt: Turnstile tokens are
    // single-use, so a stale token would block the retry.
    assert!(
        html.contains("resetCaptcha()"),
        "the widget should be reset after a rejected attempt"
    );
    // A widget that fails to load must not silently fall back to an unprotected
    // login: the button stays disabled until the challenge is solved.
    assert!(
        html.contains("setSubmitEnabled(false)"),
        "the submit button should stay disabled until the challenge is solved"
    );
}

#[test]
fn test_dashboard_html_has_alpine_directive() {
    let html = versioned(DASHBOARD_HTML);
    assert!(
        html.contains("x-data"),
        "dashboard should use Alpine.js x-data"
    );
}

#[test]
fn test_files_html_has_alpine_directive() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("x-data"),
        "files page should use Alpine.js x-data"
    );
    assert!(
        html.contains("fetch") || html.contains("/api/"),
        "files page should make API calls"
    );
}

#[test]
fn test_admin_html_has_alpine_directive() {
    let html = versioned(ADMIN_HTML);
    assert!(
        html.contains("x-data"),
        "admin page should use Alpine.js x-data"
    );
}

#[test]
fn test_bots_html_has_alpine_directive() {
    let html = versioned(BOTS_HTML);
    assert!(
        html.contains("x-data"),
        "bots page should use Alpine.js x-data"
    );
}

#[test]
fn test_account_html_has_alpine_directive() {
    let html = versioned(ACCOUNT_HTML);
    assert!(
        html.contains("x-data"),
        "account page should use Alpine.js x-data"
    );
}

#[test]
fn test_docs_html_has_content() {
    let html = versioned(DOCS_HTML);
    assert!(html.len() > 100, "docs page should have substantial content");
    assert!(
        html.contains("API") || html.contains("api") || html.contains("endpoint"),
        "docs page should reference API"
    );
}

#[test]
fn test_orphans_html_has_alpine_directive() {
    let html = versioned(ORPHANS_HTML);
    assert!(
        html.contains("x-data"),
        "orphans page should use Alpine.js x-data"
    );
}

#[test]
fn test_version_placeholder_replaced() {
    let html = versioned(DASHBOARD_HTML);
    assert!(
        !html.contains("__KEYSTONE_VERSION__"),
        "version placeholder should be replaced"
    );
    assert!(
        html.contains(KEYSTONE_VERSION),
        "version should be inserted"
    );
}

#[test]
fn test_all_html_files_have_head_tag() {
    let pages = [
        ("login", LOGIN_HTML),
        ("register", REGISTER_HTML),
        ("setup", SETUP_HTML),
        ("dashboard", DASHBOARD_HTML),
        ("files", FILES_HTML),
        ("account", ACCOUNT_HTML),
        ("admin", ADMIN_HTML),
        ("docs", DOCS_HTML),
        ("orphans", ORPHANS_HTML),
        ("bots", BOTS_HTML),
    ];
    for (name, html) in pages {
        assert!(html.contains("<head"), "{name} page missing <head> tag");
        assert!(html.contains("<title"), "{name} page missing <title> tag");
    }
}

#[test]
fn test_all_html_files_have_body_tag() {
    let pages = [
        ("login", LOGIN_HTML),
        ("register", REGISTER_HTML),
        ("setup", SETUP_HTML),
        ("dashboard", DASHBOARD_HTML),
        ("files", FILES_HTML),
        ("account", ACCOUNT_HTML),
        ("admin", ADMIN_HTML),
        ("docs", DOCS_HTML),
        ("orphans", ORPHANS_HTML),
        ("bots", BOTS_HTML),
    ];
    for (name, html) in pages {
        assert!(html.contains("<body"), "{name} page missing <body> tag");
    }
}

#[test]
fn test_all_interactive_html_files_load_alpine_js() {
    let pages = [
        ("login", LOGIN_HTML),
        ("dashboard", DASHBOARD_HTML),
        ("files", FILES_HTML),
        ("account", ACCOUNT_HTML),
        ("admin", ADMIN_HTML),
        ("bots", BOTS_HTML),
    ];
    for (name, html) in pages {
        assert!(
            html.contains("alpine.min.js") || html.contains("alpinejs"),
            "{name} page should load Alpine.js"
        );
    }
}

// ─── API Endpoint Structure Tests (check pages reference correct APIs) ──────

#[test]
fn test_files_page_references_api_endpoints() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("/api/files"),
        "files page should reference /api/files"
    );
    assert!(
        html.contains("/api/folders"),
        "files page should reference /api/folders"
    );
}

#[test]
fn test_dashboard_page_references_api() {
    let html = versioned(DASHBOARD_HTML);
    assert!(
        html.contains("/api/dashboard") || html.contains("/api/files"),
        "dashboard should reference API endpoints"
    );
}

#[test]
fn test_sidebar_has_admin_only_system_stats() {
    assert!(SIDEBAR_HTML.contains("user && user.role === 'admin'"));
    assert!(SIDEBAR_HTML.contains("Live Statistics"));
    assert!(SIDEBAR_HTML.contains("Storage"));
    assert!(SIDEBAR_HTML.contains("Cache"));
    assert!(SIDEBAR_HTML.contains("/api/admin/system/stats"));
    assert!(!SIDEBAR_HTML.contains("/api/system/stats"));
    assert!(!SIDEBAR_HTML.contains("not visible"));
    assert!(SIDEBAR_HTML.contains("10000"));
    assert!(SIDEBAR_HTML.contains("visibilitychange"));
}

#[test]
fn test_admin_page_has_one_click_update_button() {
    let html = versioned(ADMIN_HTML);
    // The apply action talks to the server, which then hands the work to the
    // operator's host (request folder or hook) — never Docker directly.
    assert!(html.contains("/api/admin/update-apply"));
    assert!(html.contains("applyUpdate"));
    assert!(html.contains("Update & Restart"));
    // The button only shows when an update exists AND a mechanism is configured.
    assert!(html.contains("isUpdateAvailable && update.canApply"));
    // Manual fallback stays available for installs with no watcher/hook.
    assert!(html.contains("!update.canApply"));
    assert!(html.contains("update.latest.url"));
    // Confirmation before triggering a restart, and a guard against re-clicks.
    assert!(html.contains("confirm("));
    assert!(html.contains("update.applying || self.update.applied"));
}

#[test]
fn test_admin_page_references_api() {
    let html = versioned(ADMIN_HTML);
    assert!(
        html.contains("/api/admin"),
        "admin page should reference /api/admin"
    );
    assert!(
        html.contains("No new commits on the tracked branch"),
        "admin page should show a friendly no-update message"
    );
}

#[test]
fn test_bots_page_references_api() {
    let html = versioned(BOTS_HTML);
    assert!(
        html.contains("/api/bot") || html.contains("/api/admin/bots"),
        "bots page should reference bot API endpoints"
    );
}

#[test]
fn test_docs_page_references_bot_api() {
    let html = versioned(DOCS_HTML);
    assert!(
        html.contains("/api/bot") || html.contains("bot"),
        "docs page should reference bot API"
    );
}

// ─── Static Asset Tests ────────────────────────────────────────────────────

#[test]
fn test_versioned_replaces_in_all_pages() {
    let pages = [
        LOGIN_HTML,
        REGISTER_HTML,
        SETUP_HTML,
        DASHBOARD_HTML,
        FILES_HTML,
        ACCOUNT_HTML,
        ADMIN_HTML,
        DOCS_HTML,
        ORPHANS_HTML,
        BOTS_HTML,
    ];
    for html in pages {
        let v = versioned(html);
        assert!(
            !v.contains("__KEYSTONE_VERSION__"),
            "all pages should have version placeholder replaced"
        );
    }
}

// ─── Cross-page Navigation Tests ───────────────────────────────────────────

#[test]
fn test_login_page_links_to_register() {
    let html = versioned(LOGIN_HTML);
    assert!(
        html.contains("/register") || html.contains("/auth/register"),
        "login page should link to register"
    );
}

#[test]
fn test_register_page_links_to_login() {
    let html = versioned(REGISTER_HTML);
    assert!(
        html.contains("/login") || html.contains("/auth/login"),
        "register page should link to login"
    );
}

#[test]
fn test_files_page_has_navigation() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("/dashboard") || html.contains("/files") || html.contains("/account"),
        "files page should have navigation links"
    );
}

#[test]
fn test_admin_page_links_to_subpages() {
    let html = versioned(ADMIN_HTML);
    assert!(
        html.contains("buckets") || html.contains("users") || html.contains("groups"),
        "admin page should reference sub-sections"
    );
}

#[test]
fn test_admin_page_upload_limit_settings_ui() {
    let html = versioned(ADMIN_HTML);
    assert!(
        html.contains("max-upload-size-mb"),
        "admin page should expose the maximum upload size setting"
    );
    assert!(
        html.contains("upload-chunk-size-mb"),
        "admin page should expose the upload chunk size setting"
    );
    assert!(
        html.contains("saveUploadLimits()"),
        "admin page should save upload limits through the settings API"
    );
    assert!(
        html.contains("uploadLimits.maxUploadMb") && html.contains("uploadLimits.chunkSizeMb"),
        "upload limit inputs should be bound to form state"
    );
}

#[test]
fn test_files_page_download_progress_panel() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("Downloading...") && html.contains("Downloads complete"),
        "files page should show a download progress panel"
    );
    assert!(
        html.contains("startDownload: function") && html.contains("cancelDownload: function"),
        "downloads should be streamed with progress and support cancellation"
    );
    assert!(
        html.contains("x-for=\"d in downloads.slice().reverse()\" :key=\"d.id\""),
        "files page should render individual download statuses"
    );
    assert!(
        html.contains("transferStatsText(d)") && html.contains("fmtBytes(t.loaded)"),
        "download progress should display transferred bytes"
    );
}

#[test]
fn test_files_page_transfer_eta_and_speed() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("applyTransferProgress: function") && html.contains("resetTransferStats: function"),
        "uploads and downloads should share speed/ETA progress tracking"
    );
    assert!(
        html.contains("fmtDuration(t.eta)") && html.contains("fmtBytes(t.speed)"),
        "transfer status should show speed and remaining time"
    );
    assert!(
        html.contains("x-text=\"transferStatsText(u)\""),
        "upload progress panel should show transferred bytes, speed and ETA"
    );
    assert!(
        html.contains("x-text=\"transferStatsText(d)\""),
        "download progress panel should show transferred bytes, speed and ETA"
    );
    assert!(
        html.contains("Finalizing…") && html.contains("Saving…"),
        "near-complete transfers should indicate finalization"
    );
}

#[test]
fn test_bots_page_api_docs_modal() {
    let html = versioned(BOTS_HTML);
    assert!(
        html.contains("showApiDocs = true") && html.contains("API Docs"),
        "bots page should have a button that opens the API docs modal"
    );
    assert!(
        html.contains("Bot API Guide") && html.contains("showApiDocs"),
        "bots page should render the API docs modal"
    );
    assert!(
        html.contains("Authorization: Bearer $BOT_KEY") && html.contains("/api/bot/buckets"),
        "API docs modal should include authentication and endpoint examples"
    );
    assert!(
        html.contains("/api/bot/files/uploads"),
        "API docs modal should document resumable chunked uploads"
    );
}

#[test]
fn test_files_page_chunked_range_download() {
    let html = versioned(FILES_HTML);
    assert!(
        html.contains("DOWNLOAD_CHUNK_SIZE") && html.contains("'Range': 'bytes=' + start + '-' + end"),
        "downloads should be requested in byte ranges so each response stays under proxy limits"
    );
    assert!(
        html.contains("r.status === 206") && html.contains("r.status === 416"),
        "chunked downloads should handle partial content and empty-file ranges"
    );
    assert!(
        html.contains("if (total > 0 && received >= total)") && html.contains("fetchAll()"),
        "range downloads should continue until the full file is assembled"
    );
}
