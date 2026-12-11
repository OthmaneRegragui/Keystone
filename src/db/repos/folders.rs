use crate::db::is_unique_violation;
use crate::error::{AppError, AppResult};
use crate::models::UserFolder;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::rows::folder_row::{FolderRecord, FolderRow};

/// Flat row for admin bucket export: folder + username.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FolderExportRow {
    pub id: String,
    pub user_id: String,
    pub username: String,
    pub bucket_name: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub created_at: String,
}

pub struct FolderRepository;

impl FolderRepository {
    /// Create a new virtual folder.
    pub async fn create(pool: &PgPool, record: FolderRecord) -> AppResult<UserFolder> {
        // Preventive guard: never persist a name with characters that could
        // break paths, regardless of which caller invokes this. Hardens the
        // data layer against future (or legacy) misuse.
        if let Err(e) = crate::utils::names::validate_component_name(&record.name) {
            return Err(AppError::BadRequest(format!(
                "invalid folder name '{}': {e}",
                record.name
            )));
        }

        let now = chrono::Utc::now().to_rfc3339();
        let id = record.id.to_string();

        sqlx::query(
            r#"INSERT INTO user_folders (id, user_id, bucket_name, parent_id, name, created_at)
               VALUES ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(&id)
        .bind(record.user_id.to_string())
        .bind(&record.bucket_name)
        .bind(record.parent_id.map(|p| p.to_string()))
        .bind(&record.name)
        .bind(&now)
        .execute(pool)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                AppError::Conflict(format!("folder '{}' already exists in this location", record.name))
            } else {
                AppError::Internal(format!("failed to create folder: {e}"))
            }
        })?;

        Self::find_by_id(pool, Uuid::parse_str(&id).unwrap())
            .await?
            .ok_or_else(|| AppError::Internal("folder not found after insert".to_string()))
    }

    /// Find a folder by ID, excluding soft-deleted folders.
    pub async fn find_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<UserFolder>> {
        let row = sqlx::query_as::<_, FolderRow>(
            "SELECT * FROM user_folders WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query folder: {e}")))?;

        Ok(row.map(UserFolder::from))
    }

    /// Find a folder by user + id (ownership check), excluding soft-deleted.
    pub async fn find_by_user_and_id(
        pool: &PgPool,
        user_id: Uuid,
        folder_id: Uuid,
    ) -> AppResult<Option<UserFolder>> {
        let row = sqlx::query_as::<_, FolderRow>(
            "SELECT * FROM user_folders WHERE user_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(user_id.to_string())
        .bind(folder_id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query folder: {e}")))?;

        Ok(row.map(UserFolder::from))
    }

    /// List direct child folders of a parent folder in a bucket (excluding deleted).
    /// parent_id = None means root level.
    pub async fn list_children(
        pool: &PgPool,
        user_id: Uuid,
        bucket_name: &str,
        parent_id: Option<Uuid>,
    ) -> AppResult<Vec<UserFolder>> {
        let rows: Vec<FolderRow> = match parent_id {
            Some(pid) => {
                sqlx::query_as(
                    "SELECT * FROM user_folders WHERE user_id = $1 AND bucket_name = $2 AND parent_id = $3 AND deleted_at IS NULL ORDER BY name ASC",
                )
                .bind(user_id.to_string())
                .bind(bucket_name)
                .bind(pid.to_string())
                .fetch_all(pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "SELECT * FROM user_folders WHERE user_id = $1 AND bucket_name = $2 AND parent_id IS NULL AND deleted_at IS NULL ORDER BY name ASC",
                )
                .bind(user_id.to_string())
                .bind(bucket_name)
                .fetch_all(pool)
                .await
            }
        }
        .map_err(|e| AppError::Internal(format!("failed to list folders: {e}")))?;

        Ok(rows.into_iter().map(UserFolder::from).collect())
    }

    /// Find a direct child folder by name, including soft-deleted rows.
    ///
    /// The unique index on `(user_id, bucket_name, parent_id, name)` also covers
    /// trashed folders, so callers that ensure a folder path (imports, backup
    /// snapshots) must be able to revive the trashed row instead of colliding
    /// with it.
    pub async fn find_by_name_including_deleted(
        pool: &PgPool,
        user_id: Uuid,
        bucket_name: &str,
        parent_id: Option<Uuid>,
        name: &str,
    ) -> AppResult<Option<UserFolder>> {
        let row = sqlx::query_as::<_, FolderRow>(
            r#"SELECT * FROM user_folders
               WHERE user_id = $1 AND bucket_name = $2
                 AND parent_id IS NOT DISTINCT FROM $3
                 AND name = $4
               ORDER BY (deleted_at IS NULL) DESC, created_at ASC
               LIMIT 1"#,
        )
        .bind(user_id.to_string())
        .bind(bucket_name)
        .bind(parent_id.map(|id| id.to_string()))
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to find folder: {e}")))?;

        Ok(row.map(UserFolder::from))
    }

    /// List child folders without user scoping (for shared folder browsing).
    pub async fn list_children_unscoped(
        pool: &PgPool,
        parent_id: Option<Uuid>,
    ) -> AppResult<Vec<UserFolder>> {
        let rows: Vec<FolderRow> = match parent_id {
            Some(pid) => {
                sqlx::query_as(
                    "SELECT * FROM user_folders WHERE parent_id = $1 AND deleted_at IS NULL ORDER BY name ASC",
                )
                .bind(pid.to_string())
                .fetch_all(pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "SELECT * FROM user_folders WHERE parent_id IS NULL AND deleted_at IS NULL ORDER BY name ASC",
                )
                .fetch_all(pool)
                .await
            }
        }
        .map_err(|e| AppError::Internal(format!("failed to list folders: {e}")))?;

        Ok(rows.into_iter().map(UserFolder::from).collect())
    }

    /// Rename a folder.
    pub async fn update_name(pool: &PgPool, id: Uuid, new_name: &str) -> AppResult<bool> {
        let affected = sqlx::query("UPDATE user_folders SET name = $1 WHERE id = $2")
            .bind(new_name)
            .bind(id.to_string())
            .execute(pool)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    AppError::Conflict(format!("folder name '{}' already exists in this location", new_name))
                } else {
                    AppError::Internal(format!("failed to rename folder: {e}"))
                }
            })?
            .rows_affected();
        Ok(affected > 0)
    }

    /// Soft-delete a folder AND all its contents recursively.
    /// Folders are soft-deleted (kept in trash for restore); files are soft-deleted too.
    pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
        // 1. Collect all descendant folder IDs (including the folder itself) via recursive CTE
        let all_folder_ids: Vec<(String,)> = sqlx::query_as(
            r#"WITH RECURSIVE tree(id) AS (
                   SELECT id FROM user_folders WHERE id = $1 AND deleted_at IS NULL
                   UNION ALL
                   SELECT uf.id FROM user_folders uf
                   INNER JOIN tree t ON uf.parent_id = t.id
                   WHERE uf.deleted_at IS NULL
               )
               SELECT id FROM tree"#,
        )
        .bind(id.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to collect folder tree: {e}")))?;

        if all_folder_ids.is_empty() {
            return Ok(false);
        }

        let mut tx = pool
            .begin()
            .await
            .map_err(|e| AppError::Internal(format!("failed to begin folder delete: {e}")))?;

        let now = chrono::Utc::now().to_rfc3339();
        let folder_id_strs: Vec<String> = all_folder_ids.iter().map(|(id,)| id.clone()).collect();

        // 2. Soft-delete ALL files in those folders
        let file_placeholders: Vec<String> = folder_id_strs
            .iter()
            .enumerate()
            .map(|(i, _)| format!("${}", i + 2))
            .collect();
        let file_sql = format!(
            "UPDATE user_files SET deleted_at = $1 WHERE folder_id IN ({}) AND deleted_at IS NULL",
            file_placeholders.join(", ")
        );
        let mut query = sqlx::query(&file_sql).bind(&now);
        for fid in &folder_id_strs {
            query = query.bind(fid);
        }
        let _ = query
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Internal(format!("failed to soft-delete files in folder tree: {e}")))?;

        // 3. Soft-delete all folders in the tree (set deleted_at instead of DELETE)
        let folder_placeholders: Vec<String> = folder_id_strs
            .iter()
            .enumerate()
            .map(|(i, _)| format!("${}", i + 2))
            .collect();
        let del_sql = format!(
            "UPDATE user_folders SET deleted_at = $1 WHERE id IN ({}) AND deleted_at IS NULL",
            folder_placeholders.join(", ")
        );
        let mut query = sqlx::query(&del_sql).bind(&now);
        for fid in &folder_id_strs {
            query = query.bind(fid);
        }
        let affected = query
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Internal(format!("failed to soft-delete folder tree: {e}")))?
            .rows_affected();

        tx.commit()
            .await
            .map_err(|e| AppError::Internal(format!("failed to commit folder delete: {e}")))?;

        Ok(affected > 0)
    }

    /// List all folders in a bucket for a user (flat list, excluding deleted).
    pub async fn list_all_for_bucket(
        pool: &PgPool,
        user_id: Uuid,
        bucket_name: &str,
    ) -> AppResult<Vec<UserFolder>> {
        let rows: Vec<FolderRow> = sqlx::query_as(
            "SELECT * FROM user_folders WHERE user_id = $1 AND bucket_name = $2 AND deleted_at IS NULL ORDER BY name ASC",
        )
        .bind(user_id.to_string())
        .bind(bucket_name)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list all folders: {e}")))?;

        Ok(rows.into_iter().map(UserFolder::from).collect())
    }

    pub async fn list_all_for_bucket_admin(
        pool: &PgPool,
        bucket_name: &str,
    ) -> AppResult<Vec<FolderExportRow>> {
        let rows = sqlx::query_as::<_, FolderExportRow>(
            r#"SELECT uf.id, uf.user_id, u.username, uf.bucket_name,
                      uf.parent_id, uf.name, uf.created_at
               FROM user_folders uf
               JOIN users u ON uf.user_id = u.id
               WHERE uf.bucket_name = $1
               ORDER BY u.username, uf.name"#,
        )
        .bind(bucket_name)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list all bucket folders admin: {e}")))?;

        Ok(rows)
    }

    /// Count files directly in a folder.
    pub async fn count_files(pool: &PgPool, folder_id: Uuid) -> AppResult<i64> {
        let result: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM user_files WHERE folder_id = $1 AND deleted_at IS NULL",
        )
        .bind(folder_id.to_string())
        .fetch_one(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to count folder files: {e}")))?;

        Ok(result.0)
    }

    /// Count subfolders directly in a folder (excluding deleted).
    pub async fn count_subfolders(pool: &PgPool, folder_id: Uuid) -> AppResult<i64> {
        let result: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM user_folders WHERE parent_id = $1 AND deleted_at IS NULL",
        )
        .bind(folder_id.to_string())
        .fetch_one(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to count subfolders: {e}")))?;

        Ok(result.0)
    }

    /// Count direct (non-deleted) files for many folders in a single query,
    /// keyed by folder id. Used by folder listings to avoid an N+1: without
    /// this, listing a folder with N children issued 2N count queries.
    pub async fn count_files_for_folders(
        pool: &PgPool,
        folder_ids: &[Uuid],
    ) -> AppResult<std::collections::HashMap<String, i64>> {
        if folder_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let ids: Vec<String> = folder_ids.iter().map(|id| id.to_string()).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT folder_id, COUNT(*)::bigint FROM user_files \
             WHERE folder_id = ANY($1) AND deleted_at IS NULL \
             GROUP BY folder_id",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to count folder files: {e}")))?;

        Ok(rows.into_iter().collect())
    }

    /// Count direct (non-deleted) subfolders for many folders in a single
    /// query, keyed by folder id. See `count_files_for_folders`.
    pub async fn count_subfolders_for_folders(
        pool: &PgPool,
        folder_ids: &[Uuid],
    ) -> AppResult<std::collections::HashMap<String, i64>> {
        if folder_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let ids: Vec<String> = folder_ids.iter().map(|id| id.to_string()).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT parent_id, COUNT(*)::bigint FROM user_folders \
             WHERE parent_id = ANY($1) AND deleted_at IS NULL \
             GROUP BY parent_id",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to count subfolders: {e}")))?;

        Ok(rows.into_iter().collect())
    }

    /// Compute recursive total size of all non-deleted files contained in each
    /// folder and its descendant subfolders. Returns a map keyed by folder id.
    pub async fn total_size_for_folders(
        pool: &PgPool,
        folder_ids: &[Uuid],
    ) -> AppResult<std::collections::HashMap<String, i64>> {
        if folder_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let ids: Vec<String> = folder_ids.iter().map(|id| id.to_string()).collect();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            r#"WITH RECURSIVE roots(id) AS (
                   SELECT UNNEST($1::text[]) AS id
               ),
               tree(root_id, id) AS (
                   SELECT r.id, r.id FROM roots r
                   UNION ALL
                   SELECT t.root_id, uf.id
                   FROM user_folders uf
                   INNER JOIN tree t ON uf.parent_id = t.id
                   WHERE uf.deleted_at IS NULL
               )
               SELECT t.root_id, COALESCE(SUM(f.size), 0)::bigint AS total_size
               FROM tree t
               LEFT JOIN user_files uuf ON uuf.folder_id = t.id AND uuf.deleted_at IS NULL
               LEFT JOIN files f ON f.id = uuf.file_id
               GROUP BY t.root_id"#,
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to compute folder sizes: {e}")))?;

        Ok(rows.into_iter().collect())
    }

    /// Build the full path for a folder by traversing the parent chain.
    pub async fn get_path(pool: &PgPool, folder_id: Uuid) -> AppResult<Vec<(Uuid, String)>> {
        let mut path = Vec::new();
        let mut current_id = Some(folder_id);
        // Guard against parent_id cycles so a corrupted tree cannot loop forever.
        let mut visited = std::collections::HashSet::new();

        while let Some(id) = current_id {
            if !visited.insert(id) {
                break;
            }
            let folder = Self::find_by_id(pool, id).await?;
            match folder {
                Some(f) => {
                    path.push((f.id, f.name));
                    current_id = f.parent_id;
                }
                None => break,
            }
        }

        path.reverse();
        Ok(path)
    }

    /// Resolve a slash-separated path (e.g. "Documents/Work") into a folder ID,
    /// walking segment by segment from root. Returns the final folder ID and its
    /// full breadcrumb path. All queries are scoped to user_id + bucket_name.
    /// Each segment is matched exactly (parameterized query, no injection risk).
    pub async fn resolve_path(
        pool: &PgPool,
        user_id: Uuid,
        bucket_name: &str,
        path: &str,
    ) -> AppResult<Option<(Uuid, Vec<(Uuid, String)>)>> {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return Ok(None);
        }

        // Guard: max 32 segments to prevent abuse
        if segments.len() > 32 {
            return Ok(None);
        }

        let mut current_parent_id: Option<Uuid> = None;
        let mut breadcrumb: Vec<(Uuid, String)> = Vec::new();

        for segment in &segments {
            // Sanitize: segment must not be empty, must not contain null bytes,
            // and must be reasonable length (255 chars max for a folder name)
            if segment.len() > 255 || segment.contains('\0') {
                return Ok(None);
            }

            let row: Option<FolderRow> = sqlx::query_as(
                "SELECT * FROM user_folders
                 WHERE user_id = $1 AND bucket_name = $2 AND name = $3
                 AND parent_id IS NOT DISTINCT FROM $4 AND deleted_at IS NULL
                 LIMIT 1",
            )
            .bind(user_id.to_string())
            .bind(bucket_name)
            .bind(*segment)
            .bind(current_parent_id.map(|id| id.to_string()))
            .fetch_optional(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to resolve folder path: {e}")))?;

            match row {
                Some(r) => {
                    let folder = UserFolder::from(r);
                    current_parent_id = Some(folder.id);
                    breadcrumb.push((folder.id, folder.name));
                }
                None => return Ok(None), // segment not found — path invalid
            }
        }

        let final_id = current_parent_id
            .ok_or_else(|| AppError::Internal("resolve_path: no final id".to_string()))?;

        // Build full breadcrumb: Root + each segment
        let mut full_path = vec![(Uuid::nil(), "Root".to_string())];
        full_path.extend(breadcrumb);

        Ok(Some((final_id, full_path)))
    }

    /// List all trashed (soft-deleted) folders for a user, ordered by deleted_at DESC.
    pub async fn list_trashed_by_user(
        pool: &PgPool,
        user_id: Uuid,
    ) -> AppResult<Vec<UserFolder>> {
        let rows: Vec<FolderRow> = sqlx::query_as(
            r#"SELECT * FROM user_folders
               WHERE user_id = $1 AND deleted_at IS NOT NULL
               ORDER BY deleted_at DESC"#,
        )
        .bind(user_id.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list trashed folders: {e}")))?;

        Ok(rows.into_iter().map(UserFolder::from).collect())
    }

    /// Find a trashed folder by user + id.
    pub async fn find_trashed_by_user_and_id(
        pool: &PgPool,
        user_id: Uuid,
        folder_id: Uuid,
    ) -> AppResult<Option<UserFolder>> {
        let row = sqlx::query_as::<_, FolderRow>(
            "SELECT * FROM user_folders WHERE user_id = $1 AND id = $2 AND deleted_at IS NOT NULL",
        )
        .bind(user_id.to_string())
        .bind(folder_id.to_string())
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to query trashed folder: {e}")))?;

        Ok(row.map(UserFolder::from))
    }

    /// Restore a soft-deleted folder (set deleted_at back to NULL).
    pub async fn restore(pool: &PgPool, id: Uuid) -> AppResult<bool> {
        let affected = sqlx::query(
            "UPDATE user_folders SET deleted_at = NULL WHERE id = $1 AND deleted_at IS NOT NULL",
        )
        .bind(id.to_string())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to restore folder: {e}")))?
        .rows_affected();

        Ok(affected > 0)
    }

    /// Permanently delete a soft-deleted folder row.
    pub async fn hard_delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
        let affected = sqlx::query(
            "DELETE FROM user_folders WHERE id = $1 AND deleted_at IS NOT NULL",
        )
        .bind(id.to_string())
        .execute(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to hard-delete folder: {e}")))?
        .rows_affected();

        Ok(affected > 0)
    }

    /// Move a folder to a new parent (or root if None).
    /// Prevents moving a folder into its own descendants (cycle detection).
    /// Also prevents moving if a folder with the same name already exists at the target location.
    pub async fn move_folder(
        pool: &PgPool,
        folder_id: Uuid,
        new_parent_id: Option<Uuid>,
    ) -> AppResult<bool> {
        // Get the folder being moved
        let folder = Self::find_by_id(pool, folder_id).await?;
        let folder = match folder {
            Some(f) => f,
            None => return Ok(false),
        };

        // Can't move into itself
        if Some(folder_id) == new_parent_id {
            return Err(AppError::BadRequest("cannot move folder into itself".into()));
        }

        // Cycle detection: if new_parent_id is set, walk up from new_parent_id
        // and make sure we never hit folder_id. A visited set also guards
        // against a pre-existing corrupted cycle, which would otherwise loop.
        if let Some(target_id) = new_parent_id {
            let mut cursor = Some(target_id);
            let mut visited = std::collections::HashSet::new();
            while let Some(current) = cursor {
                if current == folder_id {
                    return Err(AppError::BadRequest(
                        "cannot move folder into one of its own subfolders".into(),
                    ));
                }
                if !visited.insert(current) {
                    break;
                }
                let parent_folder = Self::find_by_id(pool, current).await?;
                cursor = parent_folder.and_then(|f| f.parent_id);
            }
        }

        // Check name conflict at target location
        let conflict = match new_parent_id {
            Some(pid) => {
                sqlx::query_as::<_, FolderRow>(
                    "SELECT * FROM user_folders WHERE user_id = $1 AND bucket_name = $2 AND parent_id = $3 AND name = $4 AND id != $5 AND deleted_at IS NULL LIMIT 1",
                )
                .bind(folder.user_id.to_string())
                .bind(&folder.bucket_name)
                .bind(pid.to_string())
                .bind(&folder.name)
                .bind(folder_id.to_string())
                .fetch_optional(pool)
                .await
            }
            None => {
                sqlx::query_as::<_, FolderRow>(
                    "SELECT * FROM user_folders WHERE user_id = $1 AND bucket_name = $2 AND parent_id IS NULL AND name = $3 AND id != $4 AND deleted_at IS NULL LIMIT 1",
                )
                .bind(folder.user_id.to_string())
                .bind(&folder.bucket_name)
                .bind(&folder.name)
                .bind(folder_id.to_string())
                .fetch_optional(pool)
                .await
            }
        }
        .map_err(|e| AppError::Internal(format!("failed to check folder name conflict: {e}")))?;

        if conflict.is_some() {
            return Err(AppError::Conflict(format!(
                "a folder named '{}' already exists at the target location",
                folder.name
            )));
        }

        // Perform the move
        let affected = sqlx::query("UPDATE user_folders SET parent_id = $1 WHERE id = $2")
            .bind(new_parent_id.map(|p| p.to_string()))
            .bind(folder_id.to_string())
            .execute(pool)
            .await
            .map_err(|e| AppError::Internal(format!("failed to move folder: {e}")))?
            .rows_affected();

        Ok(affected > 0)
    }

    /// List all descendant folder IDs (recursive) for share cleanup.
    pub async fn list_descendant_ids(pool: &PgPool, folder_id: Uuid) -> AppResult<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"WITH RECURSIVE tree(id) AS (
                SELECT id::text FROM user_folders WHERE id = $1
                UNION ALL
                SELECT uf.id::text FROM user_folders uf
                INNER JOIN tree t ON uf.parent_id::text = t.id
            )
            SELECT id FROM tree WHERE id != $2"#,
        )
        .bind(folder_id.to_string())
        .bind(folder_id.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Internal(format!("failed to list descendant folder ids: {e}")))?;

        Ok(rows.into_iter().map(|(id,)| id).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_folder_record_new() {
        let user_id = Uuid::new_v4();
        let record = FolderRecord::new(user_id, "my-bucket".into(), "Documents".into(), None);
        assert!(!record.id.is_nil());
        assert_eq!(record.user_id, user_id);
        assert_eq!(record.name, "Documents");
        assert!(record.parent_id.is_none());
    }

    #[test]
    fn test_folder_record_nested() {
        let user_id = Uuid::new_v4();
        let parent_id = Uuid::new_v4();
        let record = FolderRecord::new(user_id, "my-bucket".into(), "Work".into(), Some(parent_id));
        assert_eq!(record.parent_id, Some(parent_id));
    }
}
