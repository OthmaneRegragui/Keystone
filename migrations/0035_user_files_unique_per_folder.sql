-- File-name uniqueness is per folder, not per bucket.
--
-- `idx_user_files_user_file` used to be unique on
-- (user_id, file_id, original_name, bucket). That made the same content + name
-- impossible in a second folder of the same bucket, even though the two files
-- are distinct logical entries that merely share one physical blob. The upload
-- pre-check spammed the "file already exists" dialog when a user uploaded the
-- same file into another folder. Include the folder in the key so the same
-- content can be linked at the same name in different folders, while a single
-- folder still cannot contain two identical content+name links.

DROP INDEX IF EXISTS idx_user_files_user_file;
CREATE UNIQUE INDEX idx_user_files_user_file
    ON user_files (
        user_id,
        file_id,
        original_name,
        COALESCE(bucket_name, ''),
        COALESCE(folder_id, '')
    )
    WHERE purged_at IS NULL;
