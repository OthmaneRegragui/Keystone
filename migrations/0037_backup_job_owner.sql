-- Backups are stored as regular files in a user's file manager rather than as
-- raw objects at the bucket root. Each job names the user who owns the
-- generated snapshot files; that user must have upload access to the target
-- bucket. Files are written under `target_path/<YYYY-MM-DD-HH-MM-SS>/`, so a
-- changed run adds a new dated snapshot folder next to the previous ones.
--
-- The column is nullable only so the migration is safe if a deployment already
-- created jobs with the previous build; the API requires an owner on create and
-- update, and the worker refuses to run a job without one.
ALTER TABLE backup_jobs
    ADD COLUMN IF NOT EXISTS owner_user_id TEXT REFERENCES users(id) ON DELETE CASCADE;

CREATE INDEX IF NOT EXISTS idx_backup_jobs_owner
    ON backup_jobs (owner_user_id);
