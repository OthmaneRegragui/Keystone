-- Resumable chunked upload sessions.
--
-- Large uploads are split into sequential fixed-size chunks by the client so
-- each HTTP request stays well below Cloudflare Tunnel's per-request limit.
-- Chunk bytes are staged on disk; the metadata below tracks the session,
-- ordering and expiry. Uploaded chunks are recorded in `upload_chunks` and
-- removed with the session via cascade when it completes, is cancelled, or
-- expires.
CREATE TABLE IF NOT EXISTS upload_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    original_name TEXT NOT NULL,
    mime_type TEXT,
    bucket_name TEXT,
    folder_id TEXT,
    -- 'rename' | 'reject' | 'overwrite'
    conflict_mode TEXT NOT NULL DEFAULT 'rename',
    total_size BIGINT NOT NULL,
    chunk_size BIGINT NOT NULL,
    total_chunks INTEGER NOT NULL,
    -- 'active' | 'completing' | 'completed'
    status TEXT NOT NULL DEFAULT 'active',
    completed_user_file_id TEXT,
    completed_duplicate BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_upload_sessions_user_id
    ON upload_sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_upload_sessions_expires_at
    ON upload_sessions(expires_at);

CREATE TABLE IF NOT EXISTS upload_chunks (
    session_id TEXT NOT NULL REFERENCES upload_sessions(id) ON DELETE CASCADE,
    chunk_index INTEGER NOT NULL,
    size BIGINT NOT NULL,
    blake3_hash TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (session_id, chunk_index)
);
