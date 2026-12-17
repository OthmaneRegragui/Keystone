# Keystone

<p align="center">
  <img src="src/static/logo.svg" alt="Keystone logo" width="120">
</p>

<p align="center">High-performance content-addressable file storage platform built with Rust.</p>

## Features

- **Content-addressable storage** with BLAKE3 hashing for automatic deduplication
- **Multi-bucket storage** with group-based access control (RBAC)
- **Virtual folder system** for organizing files within buckets
- **Drag-and-drop uploads** with real-time progress tracking
- **Secure authentication** with JWT + Argon2 password hashing + DB-backed refresh sessions (httpOnly cookie, one-time rotation, revocation)
- **Optional Cloudflare Turnstile CAPTCHA** on the login page, verified server-side and fail-closed
- **Scoped API keys** for programmatic access (users manage their own from Account → API Keys; admins can create for any user or bot)
- **Bot accounts** with scoped API keys for automated file operations (admins manage all; eligible users manage their own)
- **Sharing** — share files and folders with other users by email (recipients can view/download but not reshare; gated by a global toggle and a per-group flag)
- **Trash** — soft-deleted files and folders with restore and permanent-delete (tree-aware)
- **Admin panel** with user management, group permissions, bucket configuration, and platform settings
- **Scheduled bucket mirroring** — admin-managed "robots" copy a source bucket into a target bucket daily (UTC), preserving each user's folder layout with independent physical copies (RAID-1 style), without charging user quotas
- **Scheduled bucket backups** — write an indexer (JSON) and/or ZIP snapshot of a bucket into another bucket, as files owned by a chosen user, under a new dated folder per run, with optional "skip when nothing changed" runs
- **Modern file explorer** with list/grid views, breadcrumbs, search, and shareable `?dir=` deep links
- **Shared sidebar navigation** across all pages (Dashboard, Files, Shared, Trash, Account, Bots, Admin) with light/dark theme toggle
- **Background workers** for garbage collection, integrity checks, reference counting, and stats
- **Strict OS-safe name validation** — one portable rule set for files, folders, and buckets
- **Rate limiting** and CORS configuration
- **Docker-ready** with multi-stage builds and a fully offline (vendored) UI

## Quick Start

```bash
cp .env.example .env

./run.sh
```

Server starts at `http://localhost:3000`. Navigate to `/setup` to create your first admin user.

## Where Are Files Saved?

Files are stored on disk under paths you configure. By default each file is saved using its **BLAKE3 hash** as the filename, so duplicates are automatically detected and deduplicated. A bucket can instead be created with the **native tree** layout, which stores files at their human-readable path (`<username>/<folder path>/<file name>`) and disables deduplication.

```
Your configured path/
├── ab/
│   └── abc123def456...      <- file stored by hash
├── cd/
│   └── cd789ef0123...      <- another file
└── ...
```

**Configure one or more directories** — the first path is the default. Add more to spread files across multiple disks:

```bash
# Single path (default)
STORAGE_LOCAL_PATHS=./storage

# Multiple paths — files spread across disks
STORAGE_LOCAL_PATHS=/mnt/disk1/storage,/mnt/disk2/storage
```

## Environment

| Value | Database | Description |
|-------|----------|-------------|
| `test` | PostgreSQL (`keystone_test`) | Fast, isolated tests. Requires a running Postgres (see [Database](#database)). |
| `development` | PostgreSQL (`keystone`) | Local dev with persistent data, derived from `POSTGRES_*`. |
| `production` | PostgreSQL | The URL is derived from `POSTGRES_*` too, or set `KEYSTONE__DATABASE__URL` explicitly. |

## Configuration

All settings use the `KEYSTONE__` prefix with `__` as the separator (e.g., `KEYSTONE__SERVER__PORT`).

### Server

| Variable | Description | Default |
|----------|-------------|---------|
| `APP_ENV` | `test`, `development`, `production` | `development` |
| `KEYSTONE__SERVER__HOST` | Bind address | `127.0.0.1` |
| `KEYSTONE__SERVER__PORT` | HTTP port | `3000` |
| `KEYSTONE__SERVER__WORKERS` | Tokio worker threads | CPU count |

### Database

The connection URL is derived from `POSTGRES_*` (percent-encoded automatically, so symbol-laden passwords work):

| Variable | Description | Default |
|----------|-------------|---------|
| `POSTGRES_HOST` | Postgres host. In docker `postgres` (or unset) uses the bundled container; any other host connects to an existing database | bare-metal: `localhost`, docker: `postgres` |
| `POSTGRES_PORT` | "Outside" (host-published) port of the bundled Postgres. The container always listens on 5432 internally and the server connects there; only the host port follows this | `5433` in `.env.example` |
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | Credentials and database name | `keystone` |
| `DATABASE_URL` / `KEYSTONE__DATABASE__URL` | Explicit connection URL — overrides the derivation | Per `APP_ENV` |
| `KEYSTONE__DATABASE__MAX_CONNECTIONS` | Max pool connections | `10` |
| `KEYSTONE__DATABASE__MIN_CONNECTIONS` | Min pool connections | `1` |

### Authentication

| Variable | Description | Default |
|----------|-------------|---------|
| `KEYSTONE__AUTH__JWT_SECRET` | HMAC signing secret | `change-me-in-production` |
| `KEYSTONE__AUTH__JWT_EXPIRATION_SECS` | Access token lifetime (seconds) | `43200` (12 hours) |
| `REFRESH_EXPIRY_DAYS` | Refresh session lifetime (days) — controls the server-side `refresh_tokens` record and the `keystone_refresh` httpOnly cookie | `30` |

### Login CAPTCHA (Cloudflare Turnstile)

Optional, and off on a default install. When active, the login page renders a Turnstile widget and `/auth/login` refuses the request unless the submitted token verifies against Cloudflare — checked *before* any database or Argon2 work, so bots never get to burn CPU on password guessing. Verification **fails closed**: if Cloudflare is unreachable, logins are refused rather than silently left unprotected.

The keys are managed from the **admin panel** (Settings), not the environment. Create a widget in the [Cloudflare dashboard](https://dash.cloudflare.com/?to=/:account/turnstile), then paste the Site Key and Secret Key into the admin settings screen and enable the toggle. They are stored in the `admin_settings` table and read on every login attempt, so rotating or enabling a key takes effect immediately without a restart or image rebuild.

The captcha only becomes active when the toggle is on **and** both keys are present. Enabling the toggle without a complete key pair is rejected loudly in the UI and logged, rather than quietly locking everyone out of login. The toggle also doubles as a kill switch for a Cloudflare outage.

The secret is **write-only**: it is accepted by `PUT /api/admin/settings/captcha` but never returned by any endpoint, and the admin form starts blank so it is never present in the browser. `GET /api/admin/settings` reports only `captcha_secret_configured`.

| Variable | Description | Default |
|----------|-------------|---------|
| `TURNSTILE_VERIFY_URL` | Verification endpoint override (self-hosted proxy, test stub) | Cloudflare's public `siteverify` |

Cloudflare's official always-pass test keys (`1x00000000000000000000AA` site / `1x0000000000000000000000000000000AA` secret) make it possible to check the whole flow without a live widget.

The public site key is also served by `GET /api/public/settings` (`captcha_enabled`, `captcha_site_key`) so API clients can mirror the login page and know whether a token is required.

### Storage

| Variable | Description | Default |
|----------|-------------|---------|
| `KEYSTONE__STORAGE__BACKEND` | Storage backend type | `local` |
| `STORAGE_LOCAL_PATHS` | Comma-separated storage directories | `./storage` |
| Upload limits | Configured in **Administration → Settings** and stored in the database (applied immediately, no restart). Max total file size (default `2048` MB) and chunk size (default `24` MB). The env vars `STORAGE_MAX_UPLOAD_SIZE_MB` / `STORAGE_UPLOAD_CHUNK_SIZE_MB` (or `KEYSTONE__STORAGE__*`) are only optional fallbacks when no admin value is saved. | — |

Resumable chunked uploads keep every HTTP request small enough to pass through a reverse proxy or Cloudflare Tunnel (~100 MB per-request limit). The maximum total file size and chunk size are managed from **Administration → Settings** in the web UI and take effect immediately for new uploads. The UI automatically switches to chunked uploads above 64 MB; API clients can use the same endpoints for any file:

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/files/uploads` | Create a session: `{ "name", "size", "mime_type"?, "bucket"?, "folder_id"?, "on_conflict"?, "chunk_size"? }` → `{ "id", "chunk_size", "total_chunks", "received_chunks", "expires_at", ... }` |
| PUT | `/api/files/uploads/:id/chunks/:index` | Upload one raw chunk of the file (body = exact chunk bytes, not multipart) |
| GET | `/api/files/uploads/:id` | Session status, including `received_chunks` for resume and the finalized `file` once completed |
| POST | `/api/files/uploads/:id/complete` | Assemble and finalize. Optional JSON overrides `{ "name", "on_conflict", "overwrite" }` let a client resolve a `409 FILE_ALREADY_EXISTS` without re-uploading chunks |
| DELETE | `/api/files/uploads/:id` | Cancel the session and delete staged chunks |

Chunks are staged on disk under `<first storage path>/.keystone-uploads/` (or the system temp directory when no local path is configured). Sessions expire after 24 hours of inactivity and a background worker removes expired sessions and their staged chunks. Completion runs the same validation, quotas, deduplication, native-layout, FTP and bot rules as `POST /api/files`, then leaves the final file and staged data cleaned up. The same routes are available under `/api/bot/files/uploads*` for bot keys.

Downloads support HTTP byte ranges on `/api/files/:id/download`, `/api/files/:id/raw`, `/api/bot/files/*`, shared-link and orphaned-file downloads. The web UI fetches large files as sequential 24 MB range requests (`Range: bytes=start-end`), so each response stays below reverse-proxy response limits, the server reads only that range from disk, and a failed chunk can resume from the exact byte offset. Range responses return `206 Partial Content` with `Content-Range`; out-of-bounds ranges return `416`. Clients that omit `Range` still receive the full file (`200 OK`) with `Accept-Ranges: bytes`.

In the Docker deployment `STORAGE_LOCAL_PATHS` is taken from `.env` (compose default: `/mnt/keystone/data`). Inside the container, bucket files land at:

```
$STORAGE_LOCAL_PATHS/<storage-path-slug>/<bucket-name>/<blake3-shards>
# e.g. /mnt/keystone/data/test1/test1/fc/bd/<blake3-hash>
```

#### Bucket storage layout

Every bucket is created with one of two physical layouts:

- **Deduplicated (BLAKE3)** — the default. Files land under `<bucket-root>/xx/yy/<blake3-hash>`; identical content is stored once and shared between uploads.
- **Native tree** — uncheck *Deduplicated (BLAKE3) storage* when creating the bucket in **Administration → Buckets**. Files are written under `<bucket-root>/<username>/<folder path>/<file name>`, mirroring the file manager exactly. Uploads are never deduplicated, renames/moves move the blob on disk, and permanently deleting a file or folder from the trash removes its blob and the directories it empties from disk immediately. Mirror jobs / imports are not available for these buckets. The layout is fixed at creation.

#### Where files live on your PC (`DATA_HOST_PATH`)

The container-side path above never changes. What changes is the *outside* half of the mount — where that folder actually lives on your machine. This is set with `DATA_HOST_PATH` in `.env`:

| `DATA_HOST_PATH` | Where files are stored on the host | Notes |
|---|---|---|
| *(empty)* | Docker named volume `storagedata` → `/var/lib/docker/volumes/keystone_storagedata/_data/` | Default. Zero setup; Docker manages the folder, it is invisible in your project. |
| `./data` | `<project>/data` — e.g. `/home/you/keystone/data` | A real folder you can see, back up and sync. Relative paths are anchored to the project root by `./docker-run.sh`. |
| `/mnt/disk1/keystone` | That exact host path | Any absolute path, e.g. a second disk or a NAS mount. |

Switching modes (for example from the default volume to `./data`) — copy existing files once, then restart:

```bash
mkdir -p data
docker run --rm -v keystone_storagedata:/from -v "$PWD/data":/to alpine \
  sh -c 'cp -a /from/. /to/ && chown -R 1000:1000 /to'
# set DATA_HOST_PATH=./data in .env, then:
./docker-run.sh
```

Ownership is fixed automatically at startup: the container's entrypoint runs as
root, `chown`s `STORAGE_LOCAL_PATHS` (the container-side path) to the non-root
`keystone` user, then drops privileges before starting the server. So the
`1000:1000` in the copy above is only needed if you want the host folder to be
writable by your own user too — the server itself works regardless of who owns
the mount. After verifying uploads work, you can free the old volume with
`docker volume rm keystone_storagedata` — but only after confirming, since until
then it holds the only copy of your files.

### Workers

| Variable | Description | Default |
|----------|-------------|---------|
| `KEYSTONE__WORKER__QUEUE_SIZE` | Worker queue capacity | `1000` |
| `KEYSTONE__WORKER__POLL_INTERVAL_MS` | Polling interval | `500` |
| `KEYSTONE__WORKER__BATCH_SIZE` | Items per batch | `10` |

### Rate Limiting

| Variable | Description | Default |
|----------|-------------|---------|
| `KEYSTONE__RATE_LIMIT__ENABLED` | Enable rate limiting | `true` |
| `KEYSTONE__RATE_LIMIT__REQUESTS_PER_SECOND` | Requests per second | `50` |
| `KEYSTONE__RATE_LIMIT__BURST_SIZE` | Burst capacity | `100` |

### CORS

| Variable | Description | Default |
|----------|-------------|---------|
| `KEYSTONE__CORS__ALLOWED_ORIGINS` | Allowed origins | `http://localhost:3000` |
| `KEYSTONE__CORS__ALLOWED_METHODS` | Allowed methods | `GET,POST,PUT,DELETE,PATCH,OPTIONS` |
| `KEYSTONE__CORS__ALLOWED_HEADERS` | Allowed headers | `authorization,content-type,x-request-id` |

## Technology Stack

| Component       | Technology                          |
|-----------------|-------------------------------------|
| Language        | Rust (edition 2021, MSRV 1.75)     |
| Backend         | Axum 0.7 + Tokio                    |
| Frontend        | Alpine.js + Tailwind CSS            |
| Database        | PostgreSQL (via SQLx)                  |
| Authentication  | JWT (HS256) + Argon2 + DB-backed refresh sessions (httpOnly cookie) |
| Content Hashing | BLAKE3                              |
| ORM             | SQLx (compile-time checked SQL)     |

## Project Structure

```
keystone/
├── src/
│   ├── main.rs              # Entry point, server setup, route definitions
│   ├── lib.rs               # AppState, module re-exports
│   ├── config.rs            # Configuration structs (KEYSTONE__* env vars)
│   ├── error.rs             # AppError, RFC 7807 Problem Details
│   ├── models/              # Domain models
│   │   ├── user.rs          # User, UserRole
│   │   ├── file.rs          # Physical file (content-addressed)
│   │   ├── user_file.rs     # Per-user file ownership (dedup bridge)
│   │   ├── folder.rs        # Virtual folders
│   │   ├── api_key.rs       # API keys with scopes
│   │   ├── admin.rs         # Bucket, AdminSetting, PlatformSettings
│   │   ├── audit.rs         # Audit log entries
│   │   ├── group.rs         # UserGroup
│   │   ├── share.rs         # SharedItem (file/folder shares between users)
│   │   └── storage_object.rs # Physical storage references
│   ├── db/
│   │   ├── pool.rs          # PostgreSQL connection pool + migrations
│   │   ├── repos/           # Repository layer (data access)
│   │   │   ├── users.rs, files.rs, user_files.rs, folders.rs
│   │   │   ├── api_keys.rs, settings.rs, buckets.rs
│   │   │   ├── groups.rs, audit.rs, storage_objects.rs, shares.rs
│   │   └── rows/            # Database row structs (incl. share_row.rs)
│   ├── api/
│   │   ├── routes.rs        # All route definitions
│   │   ├── extractors.rs    # AuthUser JWT/API-key/bot extractor
│   │   ├── validators.rs    # Input validation (scopes, DTOs)
│   │   ├── middleware/      # Rate limiting, request logging, request ID, bot gates
│   │   ├── dto/             # Data transfer objects
│   │   └── controllers/     # Request handlers
│   │       ├── auth.rs      # Login, register, refresh, change-password
│   │       ├── files.rs     # Upload, download, list, rename, move, copy, delete, trash
│   │       ├── sharing.rs   # Share items, list shared-with-me, browse/download shared
│   │       ├── health.rs    # Health checks, public settings
│   │       └── admin/       # Admin controllers
│   │           ├── stats.rs, settings.rs, buckets.rs
│   │           ├── users.rs, groups.rs, api_keys.rs, bots.rs
│   ├── storage/
│   │   ├── backend.rs       # StorageBackend trait
│   │   ├── local.rs         # LocalFsBackend implementation
│   │   ├── registry.rs      # StorageRegistry (multi-backend)
│   │   └── health.rs        # Storage health probes
│   ├── utils/
│   │   ├── auth/            # JWT, password hashing, API keys, sessions
│   │   ├── format.rs        # File size formatting
│   │   ├── hashing/         # BLAKE3 content hashing
│   │   ├── names.rs         # OS-safe name validation (files, folders, buckets)
│   │   ├── traits/          # Storage trait
│   │   └── workers/         # Background workers (GC, integrity, refcount, cleanup, stats)
│   └── static/              # HTML pages (compiled in via include_str!)
│       ├── _sidebar.html    # Shared sidebar (injected into every page)
│       ├── admin.html       # Admin panel
│       ├── docs.html        # Admin-only documentation page (/docs)
│       ├── bots.html        # Bot management page (/bots) — admins all, eligible users own
│       ├── orphans.html     # Admin-only orphaned-files page (/orphans)
│       ├── files.html       # File explorer with drag-and-drop
│       ├── shared.html      # "Shared with Me" page (/shared)
│       ├── trash.html       # Trash page (/trash) — restore / permanent delete
│       ├── account.html     # User account settings
│       ├── login.html       # Login page
│       ├── register.html    # Registration page
│       ├── logo.svg         # Brand logo (favicon + in-app)
│       └── vendor/          # Self-hosted Alpine.js + Tailwind (offline)
├── migrations/              # SQL migrations (0001-0023)
├── tests/                   # 438 tests (107 unit + 331 integration)
└── docker/                  # Docker configuration
```

## Architecture

### Content-Addressed Deduplication

Files are stored by their BLAKE3 hash, not their original name. When two users upload the same file content:

1. A single physical blob is stored (keyed by BLAKE3 hash)
2. A `ref_count` on the `files` record tracks how many users reference it
3. Each user gets their own `user_files` entry with their personal filename
4. Physical blobs are only cleaned up when `ref_count` reaches 0

### Group-Based Access Control (RBAC)

```
Users ──< group_members >── Groups ──< group_buckets >── Buckets
```

- Users belong to groups
- Groups are assigned buckets with per-bucket permissions:
  - `can_upload`: Whether members can upload files to this bucket
  - `can_download`: Whether members can download files from this bucket
  - `user_storage_limit`: Per-user storage quota within this bucket (0 = unlimited)
- Bucket permissions are merged across groups (OR for upload/download, MAX for limits)
- Buckets with `visible_to_users=true` give full access to all users automatically

Groups also carry account-level capability flags, toggled from the admin **Groups** page:

| Flag | Effect |
|------|--------|
| `allow_api_keys` | Whether members may create and manage their own API keys (from the Account → API Keys tab) |
| `allow_bots` | Whether members may create and manage their own bot accounts (from the Bots page) |
| `allow_password_change` | Whether members may change their own password |
| `allow_sharing` | Whether members may share files and folders with other users (from the Files page → Share...) |

These are evaluated with ANY-group-allow semantics: a user may use the capability if **any** of their groups permits it (a single restrictive group cannot block a member who also belongs to an allowed group). Users that belong to **no** group fall back to the global settings below (sharing excepted — see below). Admins are always allowed.

### Virtual Folders

Folders are primarily database-level constructs: in deduplicated (BLAKE3) buckets files are still stored by hash on disk. The folder hierarchy (`user_folders`) organizes files logically within a bucket using an adjacency list pattern (self-referential `parent_id`). In native-tree buckets the folder hierarchy is also materialized on disk, so the bucket directory mirrors the file manager.

### Platform Settings

Runtime-configurable settings stored in the `admin_settings` table:

| Key | Default | Description |
|-----|---------|-------------|
| `block_registrations` | `true` | Block new user registrations |
| `allow_user_api_keys` | `false` | Whether users in **no** group may create and manage their own API keys (fallback when a user belongs to no group) |
| `allow_user_bots` | `false` | Whether users in **no** group may create and manage their own bot accounts (fallback when a user belongs to no group) |
| `allow_user_password_change` | `false` | Allow non-admin users to change their password |
| `allow_user_sharing` | `true` | Master switch for user-to-user sharing. When `false`, no non-admin user can share anything. Unlike the other flags there is **no** no-group fallback for sharing: a non-admin user must belong to at least one group with `allow_sharing` to share items (recipients need no special flag — any registered user can receive a share) |

## API Reference

**Base URL:** `http://localhost:3000` — **Content-Type:** `application/json` (unless noted)
**Authentication:** `Authorization: Bearer <token>` header (JWT access token).

All endpoints except `/auth/register`, `/auth/login`, `/auth/refresh`, `/api/health/*`, and `/api/public/settings` require a bearer token. Admin endpoints require the `admin` role. The same reference is available in-app at `/docs` (admin only — server-side enforced).

Refresh tokens are stored **server-side**: only a SHA-256 hash lives in the `refresh_tokens` table, sessions survive server restarts, and every use is atomic (single-use rotation, see below). The UI also receives the refresh token as an httpOnly `keystone_refresh` cookie, so nothing token-related ever touches JS-accessible storage.

### Authentication

#### POST `/auth/register` — Register User
Public endpoint. First user automatically becomes admin.

```json
{ "username": "string (3-50 chars)", "email": "string (valid email)", "password": "string (8-128 chars)" }
```
**Response (201):** `AuthResponse` (below). **Errors:** `400` validation, `409` duplicate username/email, `403` registrations blocked.

```json
{
  "access_token": "eyJ...",
  "refresh_token": "a1b2c3...",
  "token_type": "Bearer",
  "expires_in": 43200,
  "user": { "id": "uuid", "username": "alice", "email": "alice@example.com", "role": "admin", "created_at": "2026-01-01T00:00:00Z" }
}
```

#### POST `/auth/login` — Login
```json
{ "email": "string", "password": "string", "captcha_token": "string (only when the CAPTCHA is enabled)" }
```
**Response (200):** Same `AuthResponse`. **Errors:** `401` invalid credentials, `422` missing or rejected `captcha_token`.

`captcha_token` is required only when the instance has a [Cloudflare Turnstile CAPTCHA](#login-captcha-cloudflare-turnstile) configured; it is ignored otherwise. Tokens are single-use and expire after 5 minutes, so a client must obtain a fresh one for every attempt.

#### POST `/auth/refresh` — Refresh Token
Single-use rotation of the refresh token — the old one is revoked and a new one issued, atomically. The credential is sent in the httpOnly `keystone_refresh` cookie (browser sessions); API clients may put it in the body (`refresh_token`) for backward compatibility.

Accepted as **either** the cookie or the JSON body:
```json
{ "refresh_token": "string" }        // optional — cookie preferred
```
**Response (200):** New `AuthResponse` plus a rotated `Set-Cookie: keystone_refresh=...`. **Errors:** `401` invalid/expired/revoked. **Security:** the token data is never stored in the clear — the table keeps only a SHA-256 hash of each token, and a concurrent reuse of an already-rotated token yields no new one (only one rotation ever succeeds).

#### POST `/auth/logout` — Logout
Revokes the server-side session. Accepts the httpOnly `keystone_refresh` cookie (browser) or an optional JSON body `{ "refresh_token": "string" }`; clears the cookie. A bogus token is rejected with `401` (never silently "succeeds").
**Response (200):** `{ "message": "logged out successfully" }`

#### POST `/auth/forgot-password` — Forgot Password
Always returns the same response regardless of email existence (prevents user enumeration).
```json
{ "email": "string" }
```
**Response (200):** `{ "message": "if the email exists, a reset link has been sent" }`
> Note: email sending is not yet implemented.

#### POST `/auth/change-password` — Change Password
Requires JWT. Admins always allowed; non-admins require the `allow_user_password_change` setting.
```json
{ "current_password": "string", "new_password": "string (8+ chars)" }
```
**Response (200):** `{ "message": "password updated successfully" }`

### API Keys (per-user, Account → API Keys)

Users can manage their own scoped API keys when their group has `allow_api_keys` (or the `allow_user_api_keys` setting for users in no group). Admins are always allowed. Creating/revoking keys requires a browser UI session (JWT); listing one's own keys works with a normal API key too. Bot keys are rejected on all of these.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/api-keys` | List the caller's own API keys |
| POST | `/api/api-keys` | Create a key: `{ "name", "scopes": ["files:read", ...], "expires_in_days" }` — returns `full_key` (shown once) |
| DELETE | `/api/api-keys/:id` | Permanently delete one of the caller's own keys |

### Files

#### POST `/api/files` — Upload File
Multipart form upload with content-addressed deduplication.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `file` | binary | Yes | The file to upload |
| `bucket` | text | No | Target bucket (defaults to user's first accessible bucket) |
| `folder_id` | text | No | Target folder UUID (defaults to root) |
| `on_conflict` | text | No | What to do when the same content already has this name in this folder: `rename` (default, saves as `name (2).ext`, `name (3).ext`, …), `reject` (returns `409 FILE_ALREADY_EXISTS` so an interactive client can prompt), or `overwrite` (replaces the existing file) |
| `overwrite` | text | No | Legacy boolean form of `on_conflict=overwrite` (`true`) |

**Response (201):**
```json
{
  "file": { "id": "uuid", "user_file_id": "uuid", "name": "document.pdf", "hash": "abc123...", "size": 1024, "mime_type": "application/pdf", "created_at": "2026-01-01T00:00:00Z", "ref_count": 1, "bucket_name": "default", "folder_id": null },
  "duplicate": false
}
```
When `duplicate: true`, no new blob was written — only a new `user_files` reference. Uploading the same content with the same name into a **different folder** is plain deduplication and succeeds directly; only the same folder is treated as a name conflict. **Errors:** `400` empty file, `413` too large, `403` no upload permission, `409` name conflict when `on_conflict=reject`.

For files larger than a reverse proxy's per-request limit, use the resumable chunked upload flow described under [Storage](#storage) (`POST /api/files/uploads`, `PUT /api/files/uploads/:id/chunks/:index`, `GET /api/files/uploads/:id`, `POST /api/files/uploads/:id/complete`, `DELETE /api/files/uploads/:id`). The single-request endpoint remains fully compatible for small files.

#### GET `/api/files` — List Files
Query params: `page` (default `1`), `per_page` (default `20`, max `100`), `search` (filename), `bucket` (name), `folder_id` (UUID).

**Response (200):** `{ "files": [FileDto], "total": 42, "page": 1, "per_page": 20 }`

#### GET `/api/files/:id` — Get File Metadata
**Response (200):** single `FileDto`. **Errors:** `404`.

#### GET `/api/files/:id/download` — Download File
**Response (200):** binary stream. Headers: `content-type` (MIME, fallback `application/octet-stream`), `content-disposition: attachment; filename="<sanitized>"`, `content-length`, `accept-ranges: bytes`. Send `Range: bytes=start-end` (or `bytes=start-`, `bytes=-suffix`) to receive `206 Partial Content` with `content-range`; invalid/out-of-bounds ranges return `416` with `content-range: bytes */<size>`. **Errors:** `404`, `403` no download permission, `416` range not satisfiable.

#### GET `/api/files/:id/raw` — Raw File Content (inline)
Same bytes as download but served with `content-disposition: inline`, so the browser renders images, videos, PDFs, etc. instead of saving them. Same auth and permission checks as download.
**Response (200):** binary stream. Headers: `content-type` (MIME, fallback `application/octet-stream`), `content-disposition: inline; filename="<sanitized>"`, `content-length`. **Errors:** `404`, `401`, `403` no download permission.

#### GET `/api/files/:id/verify` — Verify File Integrity
Recomputes the BLAKE3 hash and compares to the stored hash.
**Response (200):** `{ "file_id": "uuid", "user_file_id": "uuid", "expected_hash": "abc123...", "computed_hash": "abc123...", "valid": true }`

#### POST `/api/files/:id/rename` — Rename File
```json
{ "name": "new-name.pdf" }
```
**Response (200):** `{ "message": "file renamed to 'new-name.pdf'" }`

#### POST `/api/files/:id/move` — Move File
```json
{ "folder_id": "uuid | null" }
```
`null` moves to the bucket root. **Response (200):** `{ "message": "file moved" }`

#### POST `/api/files/:id/copy` — Copy File
Copies the file into another folder within the same bucket (content-addressed, so no new blob is stored unless the target differs).
```json
{ "folder_id": "uuid | null", "bucket_name"?: "target-bucket" }
```
`null` copies to the bucket root. **Response (200):** `{ "file": { ... }, "duplicate": false }`

#### Batch Operations
`file_ids` may list files from different buckets; when only files from one bucket are given, `bucket_name` is optional.

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/files/batch-move` | `{ "file_ids": [...], "folder_id"?, "bucket_name"? }` |
| POST | `/api/files/batch-copy` | `{ "file_ids": [...], "folder_id"?, "bucket_name"? }` |
| POST | `/api/files/batch-delete` | `{ "file_ids": [...] }` |

Each batch endpoint returns `{ "success": n, "failed": n, "errors": ["..."] }`.

#### DELETE `/api/files/:id` — Delete File
Removes the user's reference; the physical blob is only deleted when `ref_count` reaches 0. **Response (200):** `{ "message": "file 'document.pdf' deleted" }`

### Folders

#### GET `/api/folders` — List Folder Contents
Query params: `bucket` (required), `folder_id` (omit for root).
**Response (200):** `{ "folders": [FolderDto], "files": [FileDto], "path": [ { "id": null, "name": "Root" }, { "id": "uuid", "name": "Documents" } ] }` — `path` provides breadcrumbs.

#### GET `/api/folders/resolve?bucket_id=&path=` — Resolve a Path
Resolves a slash path (e.g. `/test/hello`) to a folder id for deep linking. `/` returns the root.

#### POST `/api/folders` — Create Folder
```json
{ "name": "Documents", "bucket_name": "default", "parent_id": "uuid | null" }
```
**Response (201):** `FolderDto`. **Errors:** `409` duplicate in same parent, `403` no upload permission.

#### POST `/api/folders/:id/rename` — Rename Folder
```json
{ "name": "New Name" }
```

#### POST `/api/folders/:id/move` — Move Folder
```json
{ "parent_id": "uuid | null" }
```
`null` moves to the bucket root. **Response (200):** `{ "message": "folder moved" }`

#### DELETE `/api/folders/:id` — Delete Folder
Children (subfolders and files) are moved to the parent (or bucket root). **Response (200):** `{ "message": "folder 'Documents' deleted" }`

### Trash

Deleting a file or folder soft-deletes it (the bytes stay on disk and the physical blob keeps its `ref_count` until it is purged). Trash preserves the folder hierarchy so an entire deleted tree can be restored at once. Permanently deleting an item in a native-tree bucket also removes its blob and any now-empty directories from the bucket path immediately, so the on-disk tree keeps mirroring the file manager.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/trash` | List the caller's trashed folders and files: `{ "folders": [TrashFolderDto], "files": [TrashFileDto] }` |
| POST | `/api/trash/file/:id/restore` | Restore a trashed file. Optional body: `{ "folder_id": "uuid \| null" }` (null = original location) |
| POST | `/api/trash/folder/:id/restore` | Restore a trashed folder and its whole subtree (files restore to their recorded location) |
| DELETE | `/api/trash/file/:id` | Permanently delete a trashed file (releases storage quota; physical blob purged when `ref_count` reaches 0, immediately for native-tree buckets) |
| DELETE | `/api/trash/folder/:id` | Permanently delete a trashed folder and everything in its subtree |

**Errors:** `404` item not in trash, `403` no permission.

### Sharing

Users can share files and folders with other registered users by email. Sharing requires the global `allow_user_sharing` setting (`true` by default) plus a group membership with the `allow_sharing` flag (admins bypass both). Each request accepts **at most 100 recipient emails** (excess is rejected with `400`, not silently dropped). Sharing a folder shares its **entire subtree** — descendant folders and files are all granted. Recipients can browse and download shared items but **cannot reshare** them. Bots are rejected on all of these endpoints.

Notable behaviors: shares are per (sharer, recipient, item) — re-sharing to the same person is idempotent; deleting a file/folder automatically removes all of its shares; recipients that don't exist (or the sharer's own email) are reported in `failed_emails`.

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/share` | Share an item: `{ "emails": ["alice@example.com", ...], "item_type": "file \| folder", "item_id": "uuid" }` — `item_id` is the `user_file_id` for files. **Response (200):** `{ "message", "shared_count", "failed_emails" }` |
| GET | `/api/share/:item_type/:item_id` | List who an item is shared with: `{ "shares": [ { "share_id", "user_id", "username", "email", "shared_at" } ] }` (owner only) |
| DELETE | `/api/share/:id` | Remove a share (only the sharer can remove their own) |
| GET | `/api/shared` | List everything shared with the current user: `{ "folders": [SharedFolderDto], "files": [SharedFileDto] }` |
| GET | `/api/shared/folder/:id/contents` | Browse a shared folder's contents (folders + files, with breadcrumbs rooted at "Shared"); a folder is accessible when it or any ancestor is shared |
| GET | `/api/shared/file/:id/download` | Download a file shared with the current user (attachment) |

**Errors:** `403` sharing disabled / group lacks permission, `404` item not found or not shared with you.

### Buckets

#### GET `/api/buckets` — List User's Accessible Buckets
**Response (200):**
```json
[ { "name": "default", "is_default": true, "can_upload": true, "can_download": true, "user_storage_limit": 0 } ]
```
`user_storage_limit: 0` means unlimited.

### Health & Public

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/health` | `{ "status": "ok", "service": "keystone-api" }` (no auth) |
| GET | `/api/health/ready` | Verifies DB connectivity: `{ "message": "ready" }` (no auth) |
| GET | `/api/public/settings` | `{ "block_registrations": true }` (no auth) |

### Bot API (only bot API keys)

Bots are automations that act on behalf of their owner. A bot is limited to **buckets and file/folder operations** — upload, download, edit (rename), create, move, copy, delete, list. It can **never** access accounts, API keys, dashboard stats, health, settings, or admin endpoints.

Bots use their own endpoint namespace **`/api/bot/*`**, which accepts **only bot API keys**. Bot keys are rejected on the regular `/api/*` endpoints, and ordinary users/API keys are rejected on `/api/bot/*` — the two surfaces are fully separated.

Every bot is scoped by its capability flags (`can_upload`, `can_download`, `can_copy`, `can_edit`, `can_delete`, `can_list`) and its **path rules** — a list of `(bucket, path, allow|block)` rows; operations outside those limits fail with `403`. A bucket with no rule is fully accessible; an empty path means the whole bucket; `block` always wins over `allow`; a bucket that has rules is fail-closed (a path is allowed only when an `allow` rule covers it and no `block` rule does).

```http
Authorization: Bearer ks_...
```

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/bot/buckets` | Buckets the bot can access (honors its path rules) |
| POST | `/api/bot/files` | Upload file (multipart) |
| GET | `/api/bot/files?bucket=&folder_id=&page=` | List files (paginated) |
| POST | `/api/bot/files/batch-move` | Move multiple files at once |
| POST | `/api/bot/files/batch-copy` | Copy multiple files at once |
| POST | `/api/bot/files/batch-delete` | Delete multiple files at once |
| GET | `/api/bot/files/:id` | File metadata |
| GET | `/api/bot/files/:id/download` | Download bytes (attachment) |
| GET | `/api/bot/files/:id/raw` | Raw bytes inline (images/videos/PDFs render in the browser) |
| GET | `/api/bot/files/:id/verify` | Verify stored bytes match the recorded hash |
| POST | `/api/bot/files/:id/rename` | Rename file (edit) |
| POST | `/api/bot/files/:id/move` | Move file between folders |
| POST | `/api/bot/files/:id/copy` | Copy file (content-addressed dedup) |
| DELETE | `/api/bot/files/:id` | Delete file |
| GET | `/api/bot/folders?bucket=&parent_id=` | List folder contents (files + folders) |
| GET | `/api/bot/folders/all` | List all folders in a bucket (for building a tree) |
| GET | `/api/bot/folders/resolve?bucket_id=&path=` | Resolve a path (e.g. `/test/hello`) to a folder id |
| POST | `/api/bot/folders` | Create folder |
| POST | `/api/bot/folders/:id/rename` | Rename folder |
| POST | `/api/bot/folders/:id/move` | Move folder to a new parent |
| DELETE | `/api/bot/folders/:id` | Delete folder |

Requests and responses are identical to the corresponding `/api/*` endpoints above. Bot capabilities and path rules are enforced on every call — for example `can_upload` gates `POST /api/bot/files` and `POST /api/bot/folders`, and the bucket's path rules restrict which paths a bot may upload into, list, or read.

### Admin (all require `admin` role)

#### Stats & Settings
| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/stats` | `{ total_users, total_files, total_buckets, total_groups, block_registrations, active_user_files, active_user_files_size, deleted_user_files, deleted_user_files_size, orphaned_physical_files, orphaned_physical_files_size }` |
| GET | `/api/admin/settings` | `{ block_registrations, allow_user_api_keys, allow_user_bots, allow_user_password_change, allow_user_sharing }` |
| PUT | `/api/admin/settings` | Update setting: `{ "key": "allow_user_api_keys", "value": "true" }` — keys: `block_registrations`, `allow_user_api_keys`, `allow_user_bots`, `allow_user_password_change`, `allow_user_sharing` (`"true"`/`"false"`) |
| GET | `/api/admin/update-check` | Check for newer commits: `{ "current_version", "current_commit", "latest"?, "update_available", "can_apply", "error"? }` — compares the commit the running binary was built from with the tracked branch HEAD via GitHub's commits API. `can_apply` is `true` when a one-click update mechanism is configured on the server |
| POST | `/api/admin/update-apply` | Request a one-click update/restart: `{ "started", "message" }`. Admin-only. Returns `400` when no update mechanism is configured. The server only writes a marker file (or execs a configured hook) — it never touches Docker itself |

The admin panel has a dedicated **Updates** tab showing the running version/commit and a **Check for Updates** button that calls this endpoint (server-side, so no CORS/rate-limit concerns for admins). Updates are tracked by **git commit, not by published releases**: `docker-run.sh` exports `KEYSTONE_GIT_COMMIT` from the checked-out repo, and the check compares it with the HEAD of `UPDATE_BRANCH` (default `main`). A plain `git pull` followed by a rebuild is therefore detected as an update even when no release was cut. The check fails soft: an unreachable or rate-limited GitHub is surfaced as an `error` string rather than a 500.

When the branch has newer commits you get one of two buttons:

- **Update & Restart** (one-click) — shown only when a mechanism is configured. Confirms, asks the server to start the update, then shows "reload this page in about a minute".
- **View commit <sha>** (manual) — shown when no mechanism is configured; links to the commit on GitHub.

**Why the server can't do it alone:** Keystone runs unprivileged inside Docker and has no access to your host's `git` or the Docker daemon. Mounting the Docker socket into the container would hand the server root-equivalent control of your machine, so Keystone deliberately does not do that. Instead the server drops a marker file into a folder that *is* shared with the host, and a small host-side script does the privileged part.

#### One-click updates (host watcher)

1. `.env` already sets `UPDATE_REQUEST_DIR=./update-requests`. `docker-run.sh` creates that folder and bind-mounts it into the container at `/mnt/keystone/update-requests`. Change the host path if you want it elsewhere.
2. Start the watcher once, in the background:

   ```bash
   nohup ./docker-run.sh watch-updates > /dev/null 2>&1 &
   ```

3. That's it. When an admin clicks **Update & Restart**, the server writes `restart-<timestamp>.request` into the folder, and the watcher runs `git pull --ff-only && ./docker-run.sh` — a fast-forward pull only, so it will refuse rather than clobber local changes, and a failed pull skips the rebuild.

The watcher does nothing until an admin requests an update, processes each marker once, and can be stopped with `pkill -f docker/auto-update.sh`. Without it you still update by running `./docker-run.sh` yourself.

The watcher is a plain background process, so it stops when the machine reboots. To make it permanent, run it as a systemd service that starts after Docker:

```ini
# /etc/systemd/system/keystone-auto-update.service
[Unit]
Description=Keystone one-click update watcher
After=docker.service
Requires=docker.service

[Service]
Type=simple
WorkingDirectory=/path/to/Keystone
ExecStart=/path/to/Keystone/docker/auto-update.sh
Restart=always
RestartSec=10

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl enable --now keystone-auto-update
```

**Other installs (systemd, VM, direct binary):** set `UPDATE_APPLY_HOOK` to the absolute path of an executable that pulls and restarts the server. The admin button runs that hook directly instead of writing a marker file.

The source repo defaults to `OthmaneRegragui/Keystone` and can be overridden with the `UPDATE_REPO` env var (`owner/repo`); the followed branch defaults to `main` and can be changed with `UPDATE_BRANCH`.

#### Buckets
| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/buckets` | List all buckets (with path, visibility, storage used/limit) |
| POST | `/api/admin/buckets` | Create: `{ "name": "archive", "path": "/mnt/archive/storage" }` (name validated) |
| POST | `/api/admin/buckets/delete` | `{ "name": "archive" }` |
| PUT | `/api/admin/buckets/visible` | `{ "name": "archive", "visible": true }` — when `visible_to_users`, bucket is accessible to all users |
| PUT | `/api/admin/buckets/edit` | `{ "original_name", "name", "path", "visible_to_users", "is_active", "storage_limit" }` (name validated) |
| POST | `/api/admin/buckets/change-path` | Move a bucket to a new on-disk location: `{ "bucket_name", "new_path" }` |
| GET | `/api/admin/backends` | List storage backends registered for all buckets |

#### Mirror Jobs
Admin-managed scheduled "robots" that copy every active user link from `source_bucket` into `target_bucket`, preserving each user's folder hierarchy. Every mirrored link gets its own physical blob in the target bucket's backend, so the target is a true replica (RAID-1 style) rather than a logical alias. Mirrored links do **not** count against users' storage quota.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/mirror-jobs` | List all jobs |
| POST | `/api/admin/mirror-jobs` | Create: `{ "name", "source_bucket", "target_bucket", "target_path": "./y/", "schedule_time": "00:00", "enabled": true, "prune": false }` |
| PUT | `/api/admin/mirror-jobs/:id` | Update a job (same body as create) |
| DELETE | `/api/admin/mirror-jobs/:id` | Delete a job; already-mirrored files are left in place |
| POST | `/api/admin/mirror-jobs/:id/run` | Queue the job for an immediate one-off run |

`schedule_time` is a daily UTC `HH:MM` start time. `target_path` is an optional virtual-folder prefix inside the target bucket: `./y/` (stored as `y`) makes a source folder `x1` appear as `y/x1`; empty mirrors into the bucket root. `prune` (default `false`) removes only target links created by that job once their matching source link no longer exists. Jobs run sequentially in the background; the admin **Mirrors** tab shows live status, last-run counts, and errors.

#### Backup Jobs
Admin-managed scheduled snapshots. Each run writes up to two artifacts into `target_bucket` under `target_path/<YYYY-MM-DD-HH-MM-SS>/` (UTC):

- `<source>-index.json` — the same export index used by *Export → Index* (users, folders, file names, hashes, sizes). Pair it with the ZIP to restore through *Import → Combined*.
- `<source>.zip` — the bucket's physical storage tree (the same archive as *Export → ZIP*).

Artifacts are created as regular files owned by the job's `owner_user_id` rather than raw storage objects, so the owning user sees each snapshot folder (`<target_path>/<timestamp>/`) in their file manager. The owner must have upload access to the target bucket; use the group ACLs to grant it. Files written by backups are not charged against the owner's storage quota (like mirror copies).

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/backup-jobs` | List all jobs |
| GET | `/api/admin/backup-jobs/owners?bucket=<name>` | List users with upload access to a bucket (valid snapshot owners) |
| POST | `/api/admin/backup-jobs` | Create: `{ "name", "source_bucket", "target_bucket", "owner_user_id", "target_path": "./backup-b1/", "include_index": true, "include_zip": true, "skip_unchanged": true, "schedule_time": "02:30", "enabled": true }` |
| PUT | `/api/admin/backup-jobs/:id` | Update a job (same body as create) |
| DELETE | `/api/admin/backup-jobs/:id` | Delete a job; already-written snapshot folders stay in the owner's file manager |
| POST | `/api/admin/backup-jobs/:id/run` | Start the job immediately and return it with `running: true` |
| GET | `/api/admin/backup-jobs/:id/artifacts/:kind` | Download the latest `index` or `zip` artifact |

`target_path` is normalized like the mirror prefix (`./backup-b1/` → `backup-b1`); when omitted it defaults to `backup-<source bucket>`. At least one of `include_index` / `include_zip` must be enabled. Every successful run creates a new dated folder, so changed runs accumulate snapshots instead of overwriting the previous one. `skip_unchanged` (default `true`) compares a fingerprint of every active source file (name, folder, hash, size), plus the destination configuration (owner, bucket, folder, selected artifacts), with the previous run; when nothing changed the run writes nothing, keeps the previous snapshot paths, and still advances the schedule and reports `No changes`. Jobs run sequentially in the background (manual runs wait for a scheduled one to finish). `POST .../run` claims the job synchronously, executes it in a background task, and returns `running: true`; the admin **Backups** tab disables the job's actions and shows a progress bar until the worker clears the flag.

#### Storage Paths
Storage paths group buckets onto on-disk directories. The current base (first `STORAGE_LOCAL_PATHS` entry) is reported by `storage-base`; new paths are created under it.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/paths` | List all storage paths with file/bucket counts |
| POST | `/api/admin/paths` | Create a path: `{ "name" }` — resolves to `<base>/<slug>` |
| DELETE | `/api/admin/paths` | Delete a path: `{ "id" }` |
| GET | `/api/admin/storage-base` | `{ "env_base" }` — the base directory new paths are created under |

#### Orphaned Files
Fully orphaned physical files are blobs whose every user reference has been soft-deleted (they waste disk but are invisible to users). Track and reclaim them here.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/orphaned-files?limit=` | `{ total, total_size_bytes, files: [OrphanedFileDto] }` |
| GET | `/api/admin/orphaned-files/facets` | `{ buckets, users }` — distinct buckets/owners for filtering |
| GET | `/api/admin/orphaned-files/:id/download` | Download an orphaned file's bytes (attachment) |
| DELETE | `/api/admin/orphaned-files/:id` | Permanently delete one orphaned physical file |
| DELETE | `/api/admin/orphaned-files` | Purge all orphaned physical files: `{ "deleted", "failed", "errors" }` |

#### Bucket Export / Import
Back up or restore a bucket. `export-index` produces a JSON manifest of users/files/folders; `export-zip` bundles that manifest with the file bytes.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/buckets/:name/export-index` | Download `bucket-index.json` manifest |
| GET | `/api/admin/buckets/:name/export-zip` | Download a ZIP of the manifest + file bytes |
| POST | `/api/admin/buckets/:name/import-index` | Import a `bucket-index.json` manifest |
| POST | `/api/admin/buckets/:name/import-file` | Import a single file |
| POST | `/api/admin/buckets/:name/import-zip` | Import from a ZIP archive |
| POST | `/api/admin/buckets/:name/import-combined` | Import a ZIP + JSON index together (multipart `zip` + `index`) |

#### Users
| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/users` | List up to 200 users with group memberships |
| GET | `/api/admin/users/single?id=<uuid>` | Single user |
| POST | `/api/admin/users` | Create: `{ "username", "email", "password", "role", "group_ids" }` |
| PUT | `/api/admin/users/update` | Update: `{ "id", "email"?, "role"?, "password"?, "group_ids"? }` — `group_ids` replaces all memberships. **Safety guards:** an admin cannot demote their own account, and the platform's **last admin can never be demoted** — the check is done in a single atomic `UPDATE`, so even two admins demoting each other concurrently can never leave the platform without an admin. Errors: `400` self-demotion or "cannot demote the last admin", `404` unknown user |
| PUT | `/api/admin/users/quota` | `{ "user_id", "storage_quota" }` (bytes; `0` = unlimited) |

#### Groups
| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/groups` | List groups with member/bucket counts |
| GET | `/api/admin/groups/detail?id=<string>` | Members + linked buckets with permissions |
| POST | `/api/admin/groups` | Create: `{ "name", "buckets"? }` — each bucket: `{ "bucket_id", "user_storage_limit"? }` |
| DELETE | `/api/admin/groups/delete` | `{ "id" }` |
| POST | `/api/admin/groups/members` | Add member: `{ "group_id", "user_id" }` |
| POST | `/api/admin/groups/members/bulk` | Add many members to many groups at once: `{ "user_ids": [...], "group_ids": [...] }` |
| DELETE | `/api/admin/groups/members/remove` | Remove member: `{ "group_id", "user_id" }` |
| POST | `/api/admin/groups/buckets` | Link bucket: `{ "group_id", "bucket_id", "user_storage_limit"? }` (`0` = unlimited per-user) |
| DELETE | `/api/admin/groups/buckets/remove` | Unlink bucket: `{ "group_id", "bucket_id" }` |
| PATCH | `/api/admin/groups/buckets/permissions` | `{ "group_id", "bucket_id", "can_upload", "can_download" }` |
| PUT | `/api/admin/groups/buckets/user-limit` | `{ "group_id", "bucket_id", "user_storage_limit" }` |
| PUT | `/api/admin/groups/permissions` | Group capability flags: `{ "group_id", "allow_api_keys", "allow_password_change", "allow_bots", "allow_sharing" }` |

#### Admin API Keys
| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/api-keys` | List all user and bot keys (`user_id`/`username` are `null` for bots) |
| POST | `/api/admin/api-keys` | Create for any user or a bot: `{ "user_id": "uuid \| null", "name", "scopes", "expires_in_days" }` — bots get a `bot_` prefix |
| DELETE | `/api/admin/api-keys/revoke` | Revoke any key: `{ "id" }` |

#### Admin Bots
Bots are managed through the UI at `/bots`. Admins see and manage **all** bots; a non-admin user may create and manage **their own** bots when their group has `allow_bots`, or (for users in no group) the `allow_user_bots` setting is enabled. These endpoints require a browser UI session (JWT) — they cannot be used with an API key. Once a bot exists, it talks to the platform exclusively through the dedicated [`/api/bot/*`](#bot-api-only-bot-api-keys) endpoints; it can never use these admin endpoints.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/admin/bots` | List all bot accounts (admin) or the caller's own bots (eligible user) |
| POST | `/api/admin/bots` | Create a bot: `{ "user_id", "name", "can_upload", "can_download", "can_copy", "can_edit", "can_delete", "can_list", "path_rules"?, "upload_limit_bytes"?, "expires_in_days"? }` — creates a scoped API key for the bot. Admins may pick any owner; an eligible user always gets a bot for themself. `path_rules` is an optional list of `{ "bucket", "path", "status": "allow" | "block" }` rows (see [Bot API](#bot-api-only-bot-api-keys)); when present the bucket is fail-closed |
| PUT | `/api/admin/bots/:id` | Update bot permissions (all fields optional) — admin any bot, eligible user own bots only |
| DELETE | `/api/admin/bots/:id` | Delete a bot and revoke its key — admin any bot, eligible user own bots only |

### Errors

All errors follow [RFC 7807 Problem Details](https://datatracker.ietf.org/doc/html/rfc7807):
```json
{ "type": "/errors/NOT_FOUND", "title": "Resource Not Found", "status": 404, "detail": "resource not found: file not found" }
```

| Code | HTTP | Description |
|------|------|-------------|
| `NOT_FOUND` | 404 | Resource does not exist |
| `UNAUTHORIZED` | 401 | Authentication required or invalid |
| `FORBIDDEN` | 403 | Insufficient permissions |
| `BAD_REQUEST` | 400 | Invalid request body or parameters |
| `CONFLICT` | 409 | Resource already exists (duplicate) |
| `INTERNAL_ERROR` | 500 | Unexpected server error |
| `STORAGE_ERROR` | 500 | Storage backend failure |
| `VALIDATION_FAILED` | 422 | Input validation failed |

Every response carries `X-Request-ID` (UUID) for tracing and the CORS origin header.

### Name Validation Rules

Files, folders, and bucket names are validated server-side (`src/utils/names.rs`) so every name is safe on all major OS filesystems. A name is rejected if it:

- is empty, or equals `.` or `..`
- contains control characters (newline, tab, etc.)
- contains any of `\ / : * ? " < > |`
- starts with a space, or ends with a space or a dot
- exceeds 255 bytes
- is a Windows reserved device name, case-insensitive (with or without extension): `CON PRN AUX NUL COM1-9 LPT1-9`

The same rules are mirrored in the browser UI, so invalid names are caught before upload. Admin imports validate per-item and skip invalid entries rather than failing wholesale.

### URL Deep Links

The Files UI keeps the current location in the URL, so pages can be bookmarked and shared:

```
/files?dir=/                Root of your current bucket
/files?dir=/test            Folder "test" at the root
/files?dir=/test/hello      Nested folder "hello"
```

`dir=/` means the bucket root; the effective bucket comes from the in-app selector (persisted per browser, or forced with the legacy `?bucket_id=&path=` params). Breadcrumb clicks, folder opens, and bucket switches rewrite the URL via `history.replaceState` — no reload. Refreshing or pasting a deep link re-resolves the path server-side; if the folder no longer exists, the UI falls back to the root.

## Web Pages

| Route | Page | Description |
|-------|------|-------------|
| `/`, `/dashboard` | Dashboard | Overview and quick actions |
| `/files` | File Explorer | Browse, upload, organize files with folders; right-click → Share... |
| `/shared` | Shared with Me | Files and folders other users shared with you — browse and download |
| `/trash` | Trash | Soft-deleted files and folders, with restore and permanent delete |
| `/account` | Account | Profile, security settings, and per-user API key management |
| `/admin` | Admin Panel | Users, groups, buckets, settings (admin only) |
| `/bots` | Bots | Bot management — admins see all, eligible users manage their own (scoped API-key accounts) |
| `/orphans` | Orphaned Files | Admin-only orphaned file reclamation — server-side enforced (`401` anonymous, `403` non-admin) |
| `/docs` | Documentation | Admin-only ops + API reference — server-side enforced (`401` anonymous, `403` non-admin) |
| `/login` | Login | User authentication |
| `/register` | Register | New user registration |
| `/setup` | Setup | First-time admin user creation |

## Development

```bash
# Run tests (requires a running PostgreSQL).
# Each test binary uses its own database (created on demand, named after the
# binary, e.g. keystone_test_api_auth_tests). Tests within a binary are
# serialized because some truncate the shared tables to reset state.
RUST_TEST_THREADS=1 cargo test

# Run with verbose output
RUST_TEST_THREADS=1 cargo test -- --nocapture

# Lint
cargo clippy -- -D warnings

# Format
cargo fmt --all
```

## Docker

```bash
# Edit .env with your settings, then:
docker compose --env-file .env -f docker/docker-compose.yml up --build
# Or use the helper script (same thing, plus convenience commands):
./docker-run.sh
```

### Docker Setup

- Multi-stage build (builder: `rust:1.75-slim`, runtime: `debian:bookworm-slim`)
- Runs as non-root `keystone` user
- Exposes port 3000
- Containers: `keystone-server` (app) and, when using the bundled database, `keystone-postgres` — prefixed names avoid collisions with existing containers
- Volumes: `pgdata` (bundled PostgreSQL data). File storage is either the `storagedata` volume or a host folder you choose with `DATA_HOST_PATH` in `.env` (see [Storage](#storage))
- All database settings come from `POSTGRES_*` in `.env`. `POSTGRES_HOST` decides the target: unset or `postgres` uses the bundled container (enabled via the `db` compose profile); any other host connects to an existing Postgres and the bundled one is not started. The server percent-encodes every URL component, so symbol-laden passwords (`@ : / %`) just work
- The bundled PostgreSQL runs on `postgres:16-alpine`. It always listens on 5432 inside the compose network; `POSTGRES_PORT` in `.env` (default 5433 in `.env.example`) is only the host-published port it is mapped to

### Reset the Database

To delete ALL data in the PostgreSQL database and start from scratch (all 23
migrations are re-run on the next start, so the schema is rebuilt exactly as on a
fresh install):

```bash
./docker-run.sh db-reset
```

This stops the server, drops every table in the database (including the migration
history), and restarts the server so the schema is recreated from the first
migration. Uploaded files on disk (the `storagedata` volume, or your
`DATA_HOST_PATH` folder if you set one) are kept — use
`./docker-run.sh reset` if you also want to destroy the storage and database
volumes.

## Database

PostgreSQL, automatic migrations on startup. Schema managed via 23 numbered migrations:

- **Development** (default): derived from `POSTGRES_*` (or `postgres://keystone:keystone@localhost:5432/keystone`) — also set by `run.sh`
- **Tests**: need a running Postgres. Each test binary creates its own database on demand, named after the binary (`keystone_test_<binary>`). Override the server with `TEST_DATABASE_BASE_URL` (default: `postgres://keystone:keystone@localhost:5432/postgres`), or set `TEST_DATABASE_URL` to use one pre-provisioned database verbatim.
- **Production**: requires `KEYSTONE__DATABASE__URL` to be set, e.g. `postgres://<user>:<pass>@host:5432/<db>`
- **Docker**: `docker-compose` runs the full stack — `keystone-server` (app) + `keystone-postgres` — and points the server at the Postgres container automatically

1. Core tables (users, files, api_keys, storage_objects, audit_logs)
2. Admin settings and buckets
3. Groups and bucket access (RBAC)
4. Bot API keys (nullable user_id)
5. Bucket storage limits
6. Per-user file ownership (dedup bridge)
7. Group bucket permissions (upload/download)
8. Group bucket user storage limits
9. User file bucket name
10. Virtual folders
11. Soft-deleted user files
12. Storage paths
13. Group bucket id
14. Integer columns → bigint
15. Storage root mount
16. Group capability flags (`allow_api_keys`, `allow_bots`, `allow_password_change`)
17. Bots table
18. Bot capabilities (copy and edit permissions)
19. Bot path rules
20. Soft-deleted folders
21. User files purged at (trash purge tracking)
22. Sharing (shared_items table, `allow_sharing` group flag, `allow_user_sharing` setting)
23. DB-backed refresh sessions (`refresh_tokens` table — hashed tokens, single-use rotation, revocation, server-restart persistence)

## License

Apache License 2.0 — see [LICENSE](LICENSE) for details.
