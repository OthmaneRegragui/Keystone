use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use crate::error::{AppError, AppResult};
use crate::utils::traits::StorageBackend;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub struct LocalFsBackend {
    root: PathBuf,
}

impl LocalFsBackend {
    pub fn new(root_path: impl Into<PathBuf>) -> AppResult<Self> {
        let root = root_path.into();
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Resolve a storage key to a path that is guaranteed to live inside
    /// `self.root`.
    ///
    /// Security contract (defense-in-depth; keys are normally internally
    /// generated blake3 shard paths, but this must hold even for hostile keys):
    /// - Rejects empty keys and keys containing NUL bytes.
    /// - Rejects `..` components (ParentDir), absolute paths (RootDir) and
    ///   Windows drive/UNC prefixes (Prefix) — all path-traversal primitives.
    /// - Rebuilds the key from its normal components (dropping `.`/empty
    ///   segments) and joins it under the root, then verifies the joined path
    ///   still lexically starts with the root.
    ///
    /// Residual risk: the check is lexical only. A symlink placed *inside* the
    /// root by a local attacker with filesystem access could still redirect a
    /// resolved path outside the root (the OS follows the link). Keys are
    /// always server-generated content-hash shard paths, so no external input
    /// reaches this resolver; fully closing the symlink vector would require
    /// canonicalization, which breaks put/delete of not-yet-existing files and
    /// introduces its own TOCTOU window.
    fn resolve(&self, key: &str) -> AppResult<PathBuf> {
        if key.is_empty() {
            return Err(AppError::BadRequest(
                "empty storage key not allowed".to_string(),
            ));
        }
        if key.contains('\0') {
            return Err(AppError::BadRequest(
                "invalid storage key".to_string(),
            ));
        }

        let path = Path::new(key);
        let mut safe = PathBuf::new();
        for component in path.components() {
            match component {
                Component::ParentDir => {
                    return Err(AppError::BadRequest(
                        "path traversal not allowed".to_string(),
                    ));
                }
                Component::RootDir => {
                    return Err(AppError::BadRequest(
                        "absolute storage keys are not allowed".to_string(),
                    ));
                }
                Component::Prefix(_) => {
                    return Err(AppError::BadRequest(
                        "windows drive paths are not allowed".to_string(),
                    ));
                }
                // CurDir components are harmless; they are dropped here.
                Component::CurDir | Component::Normal(_) => {
                    if let Component::Normal(part) = component {
                        safe.push(part);
                    }
                }
            }
        }

        // A key that normalizes to nothing (e.g. "." or "./") would resolve to
        // the root itself, which no storage operation may target.
        if safe.as_os_str().is_empty() {
            return Err(AppError::BadRequest(
                "storage key resolves to the backend root".to_string(),
            ));
        }

        let joined = self.root.join(&safe);

        // Defense in depth: the joined path must stay lexically inside root.
        // (An absolute key would have been rejected above, and `..` is rejected,
        // so this can only trigger on exotic inputs — keep the belt.)
        if !joined.starts_with(&self.root) {
            return Err(AppError::BadRequest(
                "storage key escapes the backend root".to_string(),
            ));
        }
        Ok(joined)
    }
}

#[async_trait]
impl StorageBackend for LocalFsBackend {
    async fn put(&self, key: &str, body: Bytes) -> AppResult<()> {
        let path = self.resolve(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::write(&path, &body).await?;
        Ok(())
    }

    async fn put_from_path(&self, key: &str, source: &std::path::Path) -> AppResult<()> {
        let path = self.resolve(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(source, &path).await.map_err(|e| {
            AppError::Storage(format!(
                "failed to copy staged upload to '{}': {e}",
                path.display()
            ))
        })?;
        Ok(())
    }

    async fn get(&self, key: &str) -> AppResult<Option<Bytes>> {
        let path = self.resolve(key)?;
        match fs::read(&path).await {
            Ok(data) => Ok(Some(Bytes::from(data))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AppError::Storage(e.to_string())),
        }
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> AppResult<Option<Bytes>> {
        let path = self.resolve(key)?;
        let mut file = match fs::File::open(&path).await {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(AppError::Storage(e.to_string())),
        };
        let len = file
            .metadata()
            .await
            .map_err(|e| AppError::Storage(e.to_string()))?
            .len();
        let start = start.min(len);
        let end = end.min(len).max(start);
        if end == start {
            return Ok(Some(Bytes::new()));
        }
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| AppError::Storage(e.to_string()))?;
        let mut buf = vec![0u8; (end - start) as usize];
        file.read_exact(&mut buf)
            .await
            .map_err(|e| AppError::Storage(e.to_string()))?;
        Ok(Some(Bytes::from(buf)))
    }

    async fn delete(&self, key: &str) -> AppResult<bool> {
        let path = self.resolve(key)?;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(AppError::Storage(e.to_string())),
        }
    }

    async fn exists(&self, key: &str) -> AppResult<bool> {
        let path = self.resolve(key)?;
        match fs::metadata(&path).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(AppError::Storage(e.to_string())),
        }
    }

    fn local_path(&self, key: &str) -> Option<PathBuf> {
        self.resolve(key).ok()
    }

    async fn remove_empty_dirs(&self, dir_key: &str) -> AppResult<()> {
        if dir_key.is_empty() {
            return Ok(());
        }
        let mut current = self.resolve(dir_key)?;
        loop {
            // Only remove directories that are actually empty. A missing or
            // non-empty directory stops the climb (nothing left to prune).
            match fs::read_dir(&current).await {
                Ok(mut entries) => match entries.next_entry().await {
                    Ok(None) => {}
                    _ => break,
                },
                Err(_) => break,
            }
            if fs::remove_dir(&current).await.is_err() {
                break;
            }
            // Never touch the backend root itself.
            match current.parent() {
                Some(parent) if parent != self.root && parent.starts_with(&self.root) => {
                    current = parent.to_path_buf();
                }
                _ => break,
            }
        }
        Ok(())
    }

    async fn list(&self, prefix: &str) -> AppResult<Vec<String>> {
        let prefix_path = self.resolve(prefix)?;
        let root = self.root.clone();
        let prefix_str = prefix.to_string();

        let mut keys = Vec::new();
        let mut walker = fs::read_dir(&prefix_path).await?;
        while let Some(entry) = walker.next_entry().await? {
            let full = entry.path();
            let relative = full
                .strip_prefix(&root)
                .map_err(|e| AppError::Internal(e.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            if relative.starts_with(&prefix_str) {
                keys.push(relative);
            }
        }
        keys.sort();
        Ok(keys)
    }

    fn scheme(&self) -> &str {
        "file"
    }
}
