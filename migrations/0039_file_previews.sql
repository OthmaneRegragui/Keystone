-- Server-generated previews (thumbnails and text excerpts).
--
-- Previews are derived, read-only data produced by the background preview
-- worker; originals are never modified. Keyed by the physical `files` row so
-- content-addressed duplicates share one preview, and removed alongside the
-- row (GC) via cascade.
CREATE TABLE IF NOT EXISTS file_previews (
    id TEXT PRIMARY KEY NOT NULL,
    file_id TEXT NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    -- 'thumbnail' (image/jpeg bytes) or 'text' (UTF-8 bytes).
    kind TEXT NOT NULL,
    -- 'pending' | 'ready' | 'unsupported' | 'failed'
    status TEXT NOT NULL DEFAULT 'pending',
    mime_type TEXT,
    content BYTEA,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    -- One preview per physical file: a file is either rasterised (image,
    -- video, PDF) or text-extracted (text, Word, Excel), never both.
    UNIQUE(file_id)
);

CREATE INDEX IF NOT EXISTS idx_file_previews_file_id ON file_previews(file_id);
CREATE INDEX IF NOT EXISTS idx_file_previews_status ON file_previews(status);
