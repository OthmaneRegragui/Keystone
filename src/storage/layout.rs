//! Storage-key strategies for the two bucket layouts.
//!
//! Keys are always *bucket-relative*: the backend for a bucket already roots at
//! the bucket's absolute path, so a key is the path below that root.
//!
//! - BLAKE3 (default): `xx/yy/<hash>` — content addressed, deduplicated.
//! - Native: `<username>/<folder>/…/<file name>` — mirrors the file manager so
//!   the bucket directory is directly browsable on disk.

use crate::error::{AppError, AppResult};
use crate::utils::names::validate_component_name;

/// Build the sharded content-addressed key for a BLAKE3 hash.
pub fn blake3_key(hash: &str) -> AppResult<String> {
    if hash.len() < 4 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AppError::Internal(format!(
            "invalid blake3 hash for storage key: '{hash}'"
        )));
    }
    Ok(format!("{}/{}/{}", &hash[..2], &hash[2..4], hash))
}

/// Build the native key for an upload: `<username>/<folders…>/<file name>`.
pub fn native_key(username: &str, folder_names: &[String], file_name: &str) -> AppResult<String> {
    validate_segment(username, "username")?;
    validate_component_name(file_name)
        .map_err(|e| AppError::BadRequest(format!("invalid file name: {e}")))?;

    let mut parts = Vec::with_capacity(folder_names.len() + 2);
    parts.push(username.to_string());
    for folder in folder_names {
        validate_segment(folder, "folder")?;
        parts.push(folder.clone());
    }
    parts.push(file_name.to_string());
    Ok(parts.join("/"))
}

/// Build the native key for a folder itself (used to re-key a subtree on
/// rename/move).
pub fn native_folder_prefix(username: &str, folder_names: &[String]) -> AppResult<String> {
    validate_segment(username, "username")?;
    let mut parts = Vec::with_capacity(folder_names.len() + 1);
    parts.push(username.to_string());
    for folder in folder_names {
        validate_segment(folder, "folder")?;
        parts.push(folder.clone());
    }
    Ok(parts.join("/"))
}

/// True when `key` is `prefix` itself or lives below it.
pub fn is_under(key: &str, prefix: &str) -> bool {
    key == prefix
        || (key.len() > prefix.len()
            && key.as_bytes().get(prefix.len()) == Some(&b'/')
            && key.starts_with(prefix))
}

/// Replace a `from` prefix on `key` with `to`, leaving the remainder intact.
pub fn rekey(key: &str, from: &str, to: &str) -> Option<String> {
    if key == from {
        return Some(to.to_string());
    }
    let suffix = key.strip_prefix(from)?;
    let suffix = suffix.strip_prefix('/')?;
    Some(format!("{to}/{suffix}"))
}

/// Validate a single path segment that did not come through the normal name
/// validators (usernames can legitimately be `...`-like) so it can never escape
/// or confuse the resulting path.
fn validate_segment(segment: &str, what: &str) -> AppResult<()> {
    if segment.is_empty() {
        return Err(AppError::BadRequest(format!("{what} cannot be empty")));
    }
    if segment == "." || segment == ".." {
        return Err(AppError::BadRequest(format!(
            "{what} '{segment}' cannot be used as a path segment"
        )));
    }
    if segment.contains('/') || segment.contains('\\') || segment.contains('\0') {
        return Err(AppError::BadRequest(format!(
            "{what} contains a path separator"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_key_is_sharded() {
        let hash = "abcdef1234567890".repeat(4);
        assert_eq!(blake3_key(&hash).unwrap(), format!("ab/cd/{hash}"));
        assert!(blake3_key("../").is_err());
    }

    #[test]
    fn native_key_includes_user_and_folders() {
        let key = native_key(
            "alice",
            &["docs".to_string(), "2026".to_string()],
            "report.pdf",
        )
        .unwrap();
        assert_eq!(key, "alice/docs/2026/report.pdf");
    }

    #[test]
    fn native_key_rejects_traversal_segments() {
        assert!(native_key("..", &[], "a.txt").is_err());
        assert!(native_key("a/../b", &[], "a.txt").is_err());
        assert!(native_key("alice", &["..".to_string()], "a.txt").is_err());
        assert!(native_key("alice", &[], "../a.txt").is_err());
    }

    #[test]
    fn prefix_matching_is_segment_aware() {
        assert!(is_under("alice/docs/a.txt", "alice/docs"));
        assert!(is_under("alice/docs", "alice/docs"));
        assert!(!is_under("alice/docs2/a.txt", "alice/docs"));
        assert!(!is_under("alice", "alice/docs"));
    }

    #[test]
    fn rekey_swaps_only_the_prefix() {
        assert_eq!(
            rekey("alice/docs/a.txt", "alice/docs", "alice/notes").unwrap(),
            "alice/notes/a.txt"
        );
        assert_eq!(
            rekey("alice/docs", "alice/docs", "alice/notes").unwrap(),
            "alice/notes"
        );
        assert!(rekey("bob/x", "alice/docs", "z").is_none());
    }
}
