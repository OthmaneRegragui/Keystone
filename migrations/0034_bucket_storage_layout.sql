-- Per-bucket physical storage layout.
--
-- Until now every bucket stored blobs content-addressed under
-- `xx/yy/<blake3-hash>` and deduplicated identical content. A bucket can now
-- instead use the "native" layout, which stores each upload at its
-- human-readable path (`<username>/<folder path>/<file name>`) so the bucket
-- directory mirrors the file manager. Native files cannot share a physical
-- blob, so `files` needs a layout marker and the blake3 uniqueness guarantee
-- must apply only to content-addressed rows.

ALTER TABLE buckets
    ADD COLUMN IF NOT EXISTS storage_layout TEXT NOT NULL DEFAULT 'blake3';

DO $$
BEGIN
    ALTER TABLE buckets
        ADD CONSTRAINT buckets_storage_layout_check
        CHECK (storage_layout IN ('blake3', 'native'));
EXCEPTION
    WHEN duplicate_object THEN NULL;
END $$;

ALTER TABLE files
    ADD COLUMN IF NOT EXISTS storage_layout TEXT NOT NULL DEFAULT 'blake3';

DO $$
BEGIN
    ALTER TABLE files
        ADD CONSTRAINT files_storage_layout_check
        CHECK (storage_layout IN ('blake3', 'native'));
EXCEPTION
    WHEN duplicate_object THEN NULL;
END $$;

-- The global `blake3_hash` uniqueness rule only makes sense for deduplicated
-- content. Native rows are one-per-upload and may legitimately share a hash.
DROP INDEX IF EXISTS idx_files_blake3_hash_unique;
CREATE UNIQUE INDEX IF NOT EXISTS idx_files_blake3_hash_dedup
    ON files(blake3_hash) WHERE storage_layout = 'blake3';

-- Native buckets resolve blobs by their human-readable bucket-relative path
-- (for conflict checks and on-disk renames), so that lookup needs an index.
CREATE INDEX IF NOT EXISTS idx_storage_objects_backend_path
    ON storage_objects(backend, storage_path);
