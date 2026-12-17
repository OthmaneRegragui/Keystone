use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Router;
use tokio::net::TcpListener;
use axum::middleware as axum_mw;
use axum::http::{header, HeaderName, HeaderValue, Method};
use tower_http::cors::CorsLayer;
use tracing_subscriber::EnvFilter;

use keystone::AppState;
use keystone::api::middleware::{
    assign_request_id, catch_panic, rate_limit, request_logging, security_headers, RateLimiter,
};
use keystone::db::Database;
use keystone::db::repos::{AdminSettingRepository, BucketRepository, ConnectionRepository, StoragePathRepository, UserRepository};
use keystone::error::AppResult;
use keystone::models::UserRole;
use keystone::storage::StorageRegistry;
use keystone::utils::auth::jwt::JwtService;
use keystone::utils::auth::session::{REFRESH_COOKIE_NAME, SessionService};
use uuid::Uuid;

const DASHBOARD_HTML: &str = include_str!("static/dashboard.html");
const FILES_HTML: &str = include_str!("static/files.html");
const ACCOUNT_HTML: &str = include_str!("static/account.html");
const ADMIN_HTML: &str = include_str!("static/admin.html");
const MONITOR_HTML: &str = include_str!("static/monitor.html");
const LOGIN_HTML: &str = include_str!("static/login.html");
const REGISTER_HTML: &str = include_str!("static/register.html");
const SETUP_HTML: &str = include_str!("static/setup.html");
const DOCS_HTML: &str = include_str!("static/docs.html");
const ORPHANS_HTML: &str = include_str!("static/orphans.html");
const BOTS_HTML: &str = include_str!("static/bots.html");
const TRASH_HTML: &str = include_str!("static/trash.html");
const SHARED_HTML: &str = include_str!("static/shared.html");
const SIDEBAR_HTML: &str = include_str!("static/_sidebar.html");

/// Placeholder in `login.html` replaced at serve time with the captcha site
/// key (empty when the captcha is disabled).
const TURNSTILE_SITE_KEY_PLACEHOLDER: &str = "__TURNSTILE_SITE_KEY__";

// Vendored assets (self-hosted so the UI works fully offline — no CDN).
const ALPINE_JS: &str = include_str!("static/vendor/alpine.min.js");
const TAILWIND_JS: &str = include_str!("static/vendor/tailwind.min.js");
const LOGO_SVG: &str = include_str!("static/logo.svg");
// Shared theme stylesheet: single dark-mode palette for every page.
const APP_THEME_CSS: &str = include_str!("static/app-theme.css");

const KEYSTONE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let settings = keystone::config::Settings::load().expect("failed to load configuration");

    // Prime the CPU sampler before the first metrics request arrives.
    keystone::api::controllers::health::initialize_system_metrics();
    keystone::api::controllers::admin::monitor::initialize_monitor_metrics();

    // Record whether we are in production: internal error details are redacted
    // from client responses and HSTS is emitted only then.
    keystone::error::set_production(settings.is_production());

    tracing::info!("Keystone v{}", env!("CARGO_PKG_VERSION"));
    tracing::info!("Environment: {}", settings.app_env);

    // Fail closed in production: refuse to start with default or weak secrets.
    if settings.is_production() {
        let jwt_secret = &settings.auth.jwt_secret;
        if jwt_secret.contains("change-me") || jwt_secret.len() < 32 {
            panic!(
                "refusing to start in production: JWT_SECRET is unset, the default, or shorter \
                 than 32 bytes. Generate one with: openssl rand -base64 32"
            );
        }
        let encryption_token = &settings.security.encryption_token;
        if encryption_token.contains("change-me") || encryption_token.len() < 16 {
            panic!(
                "refusing to start in production: ENCRYPTION_TOKEN is unset, the default, or \
                 shorter than 16 bytes. Generate one with: openssl rand -base64 32"
            );
        }
    } else {
        if settings.auth.jwt_secret.contains("change-me") {
            tracing::warn!(
                "JWT_SECRET is still the default value; set a strong random secret before deploying"
            );
        }
        if settings.security.encryption_token.contains("change-me") {
            tracing::warn!(
                "ENCRYPTION_TOKEN is still the default value; set a strong random token before deploying"
            );
        }
    }

    // The login CAPTCHA keys are admin-managed (admin settings screen), so there
    // is nothing to validate here at boot; a half-configured captcha is detected
    // per request and reported to the admin who enabled it.

    let db = Database::new_with_config(&settings.database)
        .await
        .expect("failed to connect to database");

    let jwt_service = JwtService::new(
        &settings.auth.jwt_secret,
        (settings.auth.jwt_expiration_secs / 60) as u64,
    );

    // Refresh tokens live for REFRESH_EXPIRY_DAYS days (default 30), matching
    // the .env.example documentation, instead of a hardcoded 12 hours.
    let refresh_expiry_days: u64 = std::env::var("REFRESH_EXPIRY_DAYS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(30);
    let session_service =
        SessionService::new(db.pool().clone(), refresh_expiry_days.saturating_mul(24 * 60));

    // Key for decrypting FTP passwords and captcha secrets at rest (derived
    // once from the deployment token and reused for backend init + AppState).
    let secrets = keystone::utils::secrets::Secrets::from_token(&settings.security.encryption_token);

    let mut storage = StorageRegistry::new();

    // No buckets are ever auto-seeded — not even on a fresh install. The
    // buckets table starts empty and stays empty until an admin creates a
    // bucket through the admin UI (which registers its storage backend on
    // the fly). Here we only register backends for buckets that already
    // exist in the database, so their files stay reachable across restarts.
    //
    // A bucket inherits its backend from the storage path it lives under, and
    // that path from the connection it assigns, so load the paths and
    // connections first and resolve each bucket's owner by prefix.
    let storage_paths = match StoragePathRepository::list(db.pool()).await {
        Ok(paths) => paths,
        Err(e) => panic!("failed to list storage paths at startup: {e}"),
    };
    let connections: std::collections::HashMap<String, keystone::models::Connection> =
        match ConnectionRepository::list(db.pool()).await {
            Ok(conns) => conns.into_iter().map(|c| (c.id.clone(), c)).collect(),
            Err(e) => panic!("failed to list connections at startup: {e}"),
        };
    match BucketRepository::list(db.pool()).await {
        Ok(existing) => {
            for b in &existing {
                let owning = keystone::storage::find_owning_path(&storage_paths, &b.path);
                let connection = owning
                    .and_then(|p| p.connection_id.as_ref())
                    .and_then(|id| connections.get(id));
                let backend =
                    keystone::storage::build_backend(b, owning, connection, &secrets).unwrap_or_else(|e| {
                        panic!(
                            "failed to init storage for bucket '{}' at '{}': {e}",
                            b.name, b.path
                        )
                    });
                let kind = match connection {
                    Some(c) => c.connection_type.as_str(),
                    None => "local",
                };
                tracing::info!("Storage [{}]: {} ({})", b.name, b.path, kind);
                storage.register(b.name.clone(), backend);
            }
        }
        Err(e) => {
            // Do NOT treat a failed list as "no buckets": that could hide
            // existing buckets and lose access to their files. Fail fast instead.
            panic!("failed to list existing buckets at startup: {e}");
        }
    }

    let state = Arc::new(AppState {
        db,
        jwt_service,
        storage: RwLock::new(storage),
        session_service,
        captcha_service: keystone::utils::auth::captcha::CaptchaService::new(
            &settings.captcha,
            &settings.security.encryption_token,
        ),
        secrets,
        config: settings.clone(),
        backup_lock: tokio::sync::Mutex::new(()),
    });
    // Access points configured before the secrets module existed read the
    // global instance; installing it here makes legacy readers consistent too.
    keystone::utils::secrets::Secrets::from_token(&settings.security.encryption_token)
        .install_global();

    // Scheduled bucket-mirroring jobs. The scheduler is independent of the
    // dormant WorkerScheduler so existing background workers keep their
    // current (disabled) behaviour.
    let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let mirror_shutdown = shutdown_tx.subscribe();
    let mirror_state = state.clone();
    tokio::spawn(async move {
        keystone::utils::workers::mirror::run_mirror_scheduler(mirror_state, mirror_shutdown).await;
    });

    // Scheduled bucket-backup jobs (indexer and/or ZIP into another bucket).
    let backup_shutdown = shutdown_tx.subscribe();
    let backup_state = state.clone();
    tokio::spawn(async move {
        keystone::utils::workers::backup::run_backup_scheduler(backup_state, backup_shutdown).await;
    });

    // Background preview generation: thumbnails for images/videos/PDFs and
    // text excerpts for plain text and Word/Excel documents. Polls at the
    // configured worker interval so uploads are picked up promptly.
    let preview_shutdown = shutdown_tx.subscribe();
    let preview_state = state.clone();
    let preview_interval =
        Duration::from_millis(settings.worker.poll_interval_ms.max(250));
    tokio::spawn(async move {
        keystone::utils::workers::preview::run_preview_worker(
            preview_state,
            preview_interval,
            preview_shutdown,
        )
        .await;
    });

    // Background cleanup of abandoned/stale chunked-upload sessions and their
    // staged chunks.
    let upload_cleanup_shutdown = shutdown_tx.subscribe();
    let upload_cleanup_state = state.clone();
    tokio::spawn(async move {
        keystone::utils::workers::uploads::run_upload_cleanup_worker(
            upload_cleanup_state,
            Duration::from_secs(300),
            upload_cleanup_shutdown,
        )
        .await;
    });

    // axum's default body limit (2 MiB) would otherwise reject multipart
    // uploads larger than that before the handler's own per-field cap applies.
    let upload_limit = settings
        .storage
        .max_upload_size_mb
        .saturating_mul(1024 * 1024)
        .saturating_add(4 * 1024 * 1024) as usize;
    let api_routes =
        keystone::api_routes().layer(axum::extract::DefaultBodyLimit::max(upload_limit));

    let cors_origins: Vec<HeaderValue> = settings.cors.allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();

    let cors_methods: Vec<Method> = settings.cors.allowed_methods
        .iter()
        .filter_map(|m| m.parse().ok())
        .collect();

    let cors_headers: Vec<HeaderName> = settings.cors.allowed_headers
        .iter()
        .filter_map(|h| h.parse().ok())
        .collect();

    let cors = CorsLayer::new()
        .allow_origin(cors_origins)
        .allow_methods(cors_methods)
        .allow_headers(cors_headers)
        .max_age(Duration::from_secs(settings.cors.max_age_secs))
        .allow_credentials(settings.cors.allow_credentials);

    // Per-IP rate limiter, honoring RateLimitConfig. Applied to every route
    // (including the unauthenticated /auth/login and /auth/register), so
    // brute-force and request-flooding are throttled.
    let limiter = Arc::new(RateLimiter::new(
        settings.rate_limit.enabled,
        settings.rate_limit.requests_per_second,
        settings.rate_limit.burst_size,
        settings.rate_limit.trust_proxy_headers,
    ));

    let app = Router::new()
        .merge(api_routes)
        .fallback(ui_handler)
        .layer(axum_mw::from_fn(security_headers))
        .layer(cors)
        .layer(axum_mw::from_fn(catch_panic))
        .layer(axum_mw::from_fn(request_logging))
        .layer(axum_mw::from_fn(assign_request_id))
        .layer(axum_mw::from_fn_with_state(limiter.clone(), rate_limit))
        .layer(axum::extract::Extension(state.clone()))
        .with_state(state.clone());

    let address = settings.server.address();
    let listener = TcpListener::bind(&address)
        .await
        .expect("failed to bind to address");

    tracing::info!("Server listening on http://{address}");

    // `into_make_service_with_connect_info` makes the TCP peer address
    // available to the rate limiter via `ConnectInfo<SocketAddr>`.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_tx))
    .await
    .expect("server error");
}

async fn shutdown_signal(shutdown_tx: tokio::sync::broadcast::Sender<()>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Shutdown signal received, starting graceful shutdown");
    let _ = shutdown_tx.send(());
}

async fn ui_handler(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> Response {
    let path = uri.path();

    match path {
        "/static/vendor/alpine.min.js" => (
            [
                (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            ALPINE_JS,
        )
            .into_response(),
        "/static/vendor/tailwind.min.js" => (
            [
                (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            TAILWIND_JS,
        )
            .into_response(),
        "/logo.svg" => (
            [
                (header::CONTENT_TYPE, "image/svg+xml"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            LOGO_SVG,
        )
            .into_response(),
        "/static/app-theme.css" => (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            APP_THEME_CSS,
        )
            .into_response(),
        "/auth/login" | "/login" => {
            // The captcha site key is public by design (Cloudflare ships it to
            // every visitor's browser), so it is embedded straight into the page
            // instead of costing the login form an extra request. It is read per
            // request (not cached at boot) so an admin enabling or rotating the
            // key sees the change on the next page load. It is empty when no
            // captcha is configured, which is what keeps the widget hidden on a
            // default install.
            let site_key = state
                .captcha_service
                .site_key(state.db.pool())
                .await
                .unwrap_or_default();
            let html = LOGIN_HTML.replace(
                TURNSTILE_SITE_KEY_PLACEHOLDER,
                &js_string_escape(&site_key),
            );
            HtmlResponse(versioned(&html)).into_response()
        }
        "/auth/register" | "/register" => {
            let blocked = AdminSettingRepository::get_bool(state.db.pool(), "block_registrations")
                .await
                .unwrap_or(true);
            if blocked {
                Redirect::to("/login").into_response()
            } else {
                // Same captcha-site-key injection as the login page so the
                // register form can render the Turnstile widget when enabled.
                let site_key = state
                    .captcha_service
                    .site_key(state.db.pool())
                    .await
                    .unwrap_or_default();
                let html = REGISTER_HTML.replace(
                    TURNSTILE_SITE_KEY_PLACEHOLDER,
                    &js_string_escape(&site_key),
                );
                HtmlResponse(versioned(&html)).into_response()
            }
        }
        "/setup" => {
            // Setup is only valid before the first user exists.
            let has_users = UserRepository::count(state.db.pool())
                .await
                .map(|c| c > 0)
                .unwrap_or(false);
            if has_users {
                Redirect::to("/login").into_response()
            } else {
                HtmlResponse(versioned(SETUP_HTML)).into_response()
            }
        }
        _ => {
            let has_users = UserRepository::count(state.db.pool())
                .await
                .map(|c| c > 0)
                .unwrap_or(false);

            if !has_users {
                return Redirect::to("/setup").into_response();
            }

            match path {
                "/" | "/dashboard" => HtmlResponse(versioned(DASHBOARD_HTML)).into_response(),
                "/files" => HtmlResponse(versioned(FILES_HTML)).into_response(),
                "/trash" => HtmlResponse(versioned(TRASH_HTML)).into_response(),
                "/shared" => HtmlResponse(versioned(SHARED_HTML)).into_response(),
                "/account" => HtmlResponse(versioned(ACCOUNT_HTML)).into_response(),
                "/admin" => admin_page(headers, &state, ADMIN_HTML).await,
                "/monitor" => admin_page(headers, &state, MONITOR_HTML).await,
                "/docs" => admin_page(headers, &state, DOCS_HTML).await,
                "/orphans" => admin_page(headers, &state, ORPHANS_HTML).await,
                "/bots" => HtmlResponse(versioned(BOTS_HTML)).into_response(),
                _ => (StatusCode::NOT_FOUND, "Not Found").into_response(),
            }
        }
    }
}

struct HtmlResponse(String);

/// Serve an admin-only page. The caller must prove an admin identity either
/// through the Bearer JWT (Authorization header) or the httpOnly refresh
/// session cookie — both are resolved to a user id and the role is re-checked
/// against the live database row before any HTML is served. Anonymous callers
/// get 401 and authenticated non-admins get 403, so the admin UI shell is
/// never served to unauthenticated browsers (a stale-but-valid JWT for a
/// demoted user is rejected because the role claim is not trusted on its own).
async fn admin_page(
    headers: axum::http::HeaderMap,
    state: &Arc<AppState>,
    html: &'static str,
) -> Response {
    match admin_identity(&headers, state).await {
        Ok(AdminGate::Admin) => HtmlResponse(versioned(html)).into_response(),
        Ok(AdminGate::Forbidden) => (StatusCode::FORBIDDEN, "Forbidden").into_response(),
        Ok(AdminGate::Unauthenticated) => (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

enum AdminGate {
    Admin,
    Forbidden,
    Unauthenticated,
}

/// Resolve a request to an admin identity. Mirrors how the API extracts the
/// authenticated user: the credential (JWT or refresh cookie) is validated,
/// then the role is read from the `users` table rather than from the token.
async fn admin_identity(
    headers: &axum::http::HeaderMap,
    state: &Arc<AppState>,
) -> AppResult<AdminGate> {
    let user_id: Uuid = if let Some(auth) = headers
        .get(header::AUTHORIZATION)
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
        .get(header::COOKIE)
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
/// The value is opaque and is validated against the database before use.
fn parse_refresh_cookie(header: &str) -> Option<String> {
    header.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(REFRESH_COOKIE_NAME)
            .and_then(|rest| rest.strip_prefix('='))
            .map(str::to_owned)
    })
}

fn versioned(html: &str) -> String {
    html.replace("<!--SIDEBAR-->", SIDEBAR_HTML)
        .replace("__KEYSTONE_VERSION__", KEYSTONE_VERSION)
}

/// Escape a value so it can be embedded inside a double-quoted JavaScript
/// string literal. The Turnstile site key comes from the operator's
/// environment, so it is escaped defensively before being written into an
/// inline `<script>` block.
fn js_string_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            // `<`, `>` and `&` cannot close the surrounding <script> element.
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

impl IntoResponse for HtmlResponse {
    fn into_response(self) -> Response {
        axum::response::Html(self.0).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_string_escape_leaves_ordinary_site_keys_alone() {
        // Real Turnstile site keys are alphanumeric with dashes/underscores;
        // they must pass through byte-for-byte or the widget would not render.
        assert_eq!(js_string_escape("0x4AAAAAAADnPIDROrmt1Wwj"), "0x4AAAAAAADnPIDROrmt1Wwj");
        assert_eq!(js_string_escape(""), "");
    }

    #[test]
    fn js_string_escape_neutralizes_string_and_script_breakers() {
        // The site key is operator-supplied, so a value crafted to break out of
        // the JS string literal (or close the <script> element) must not.
        assert_eq!(js_string_escape("a\"b"), "a\\\"b");
        assert_eq!(js_string_escape("a\\b"), "a\\\\b");
        assert_eq!(js_string_escape("a'b"), "a\\'b");
        assert_eq!(js_string_escape("</script>"), "\\u003c/script\\u003e");
        assert_eq!(js_string_escape("a\nb"), "a\\nb");
        assert_eq!(js_string_escape("a\u{0}b"), "a\\u0000b");
        assert_eq!(js_string_escape("a\u{7}b"), "a\\u0007b");
    }

    #[test]
    fn versioned_substitutes_version_only() {
        assert_eq!(versioned("v=__KEYSTONE_VERSION__"), format!("v={KEYSTONE_VERSION}"));
        // The site key placeholder is substituted separately, per request.
        assert!(versioned(TURNSTILE_SITE_KEY_PLACEHOLDER).contains(TURNSTILE_SITE_KEY_PLACEHOLDER));
    }
}
