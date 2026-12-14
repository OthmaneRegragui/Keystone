-- Backup jobs can now repeat daily, weekly or monthly instead of only daily.
--
-- `schedule_time` keeps storing the UTC start time as HH:MM. `schedule_day`
-- carries the selected weekday (0 = Sunday … 6 = Saturday) for weekly jobs or
-- the day of month (1…31, clamped to the month's last day) for monthly jobs.
-- Daily jobs keep it NULL.
ALTER TABLE backup_jobs
    ADD COLUMN IF NOT EXISTS schedule_freq TEXT NOT NULL DEFAULT 'daily';

ALTER TABLE backup_jobs
    ADD COLUMN IF NOT EXISTS schedule_day INTEGER;

DO $$
BEGIN
    ALTER TABLE backup_jobs
        ADD CONSTRAINT backup_jobs_schedule_freq_check
        CHECK (schedule_freq IN ('daily', 'weekly', 'monthly'));
EXCEPTION
    WHEN duplicate_object THEN NULL;
END $$;

DO $$
BEGIN
    ALTER TABLE backup_jobs
        ADD CONSTRAINT backup_jobs_schedule_day_check
        CHECK (
            (schedule_freq = 'daily' AND schedule_day IS NULL)
            OR (schedule_freq = 'weekly' AND schedule_day BETWEEN 0 AND 6)
            OR (schedule_freq = 'monthly' AND schedule_day BETWEEN 1 AND 31)
        );
EXCEPTION
    WHEN duplicate_object THEN NULL;
END $$;
