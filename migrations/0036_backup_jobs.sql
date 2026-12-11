-- Admin-managed scheduled backup jobs.
--
-- A job writes a snapshot of `source_bucket` into `target_bucket`:
--   * an indexer (the same JSON document as the export-index endpoint), and/or
--   * a ZIP archive of the bucket's physical storage tree.
-- Artifacts land under `target_path` inside the target bucket, using stable
-- file names so a re-run replaces the previous snapshot instead of piling up
-- timestamped copies. When `skip_unchanged` is set, a run whose source
-- fingerprint matches the previous run writes nothing.
CREATE TABLE IF NOT EXISTS backup_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    source_bucket TEXT NOT NULL REFERENCES buckets(name) ON UPDATE CASCADE ON DELETE CASCADE,
    target_bucket TEXT NOT NULL REFERENCES buckets(name) ON UPDATE CASCADE ON DELETE CASCADE,
    -- '/'-separated folder chain inside the target bucket (no leading './' or
    -- trailing '/'). Empty means the bucket root.
    target_path TEXT NOT NULL DEFAULT '',
    include_index BOOLEAN NOT NULL DEFAULT TRUE,
    include_zip BOOLEAN NOT NULL DEFAULT TRUE,
    skip_unchanged BOOLEAN NOT NULL DEFAULT TRUE,
    -- Daily UTC start time in HH:MM (24-hour) form.
    schedule_time TEXT NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    running BOOLEAN NOT NULL DEFAULT FALSE,
    running_since TEXT,
    last_run_at TEXT,
    last_finished_at TEXT,
    next_run_at TEXT,
    last_status TEXT,
    last_error TEXT,
    last_files_count INTEGER NOT NULL DEFAULT 0,
    last_source_bytes BIGINT NOT NULL DEFAULT 0,
    -- Fingerprint of the source bucket contents at the last successful run.
    last_signature TEXT,
    -- Metadata for the artifact that is currently stored in the target bucket.
    index_path TEXT,
    index_size BIGINT,
    index_hash TEXT,
    zip_path TEXT,
    zip_size BIGINT,
    zip_hash TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CONSTRAINT backup_jobs_distinct_buckets CHECK (source_bucket <> target_bucket),
    CONSTRAINT backup_jobs_has_output CHECK (include_index OR include_zip)
);

CREATE INDEX IF NOT EXISTS idx_backup_jobs_due
    ON backup_jobs (next_run_at)
    WHERE NOT running;

CREATE INDEX IF NOT EXISTS idx_backup_jobs_source_bucket
    ON backup_jobs (source_bucket);
