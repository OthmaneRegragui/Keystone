-- Optional virtual-folder prefix inside the target bucket. When set, every
-- mirrored item is placed under this folder chain (e.g. "y" makes source
-- folder "x1" appear as "y/x1"). Stored as '/'-separated folder names with no
-- leading "./" or trailing "/"; empty means the bucket root.
ALTER TABLE mirror_jobs
    ADD COLUMN IF NOT EXISTS target_path TEXT NOT NULL DEFAULT '';
