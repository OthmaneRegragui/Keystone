use std::collections::HashMap;

use async_trait::async_trait;
use axum::body::Bytes;

use crate::error::{AppError, AppResult};

/// One entry in a remote directory listing, used by the UI's cloud-sync
/// indicators. Names are relative to the listed directory, not full keys.
#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    /// `None` for directories or when the server did not report a size.
    pub size: Option<u64>,
}

/// Backend-agnostic async storage trait.
///
/// Implementations provide concrete storage backends (e.g. local filesystem).
/// All keys are assumed to be unique string identifiers within a single backend namespace.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// Store a blob under the given key.
    ///
    /// If the key already exists the implementation MUST overwrite the previous value.
    async fn put(&self, key: &str, body: Bytes) -> AppResult<()>;

    /// Store a blob whose bytes are staged in a local file.
    ///
    /// Backends that can copy or stream from disk should override this so
    /// large uploads never have to be loaded into memory as one `Bytes`
    /// buffer. The default reads the file into memory and delegates to `put`.
    async fn put_from_path(&self, key: &str, path: &std::path::Path) -> AppResult<()> {
        let data = tokio::fs::read(path).await.map_err(|e| {
            AppError::Storage(format!("failed to read staged upload: {e}"))
        })?;
        self.put(key, Bytes::from(data)).await
    }

    /// Retrieve a blob by key.
    ///
    /// Returns `Ok(None)` when the key does not exist.
    async fn get(&self, key: &str) -> AppResult<Option<Bytes>>;

    /// Retrieve the byte range `start..end` (end exclusive) of a blob by key.
    ///
    /// Returns `Ok(None)` when the key does not exist. The range is clamped to
    /// the blob length, so callers should not assume the returned buffer is
    /// exactly `end - start` bytes. Backends that can read ranges without
    /// loading the whole object (local disk) should override this so large
    /// downloads stay memory-bounded.
    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> AppResult<Option<Bytes>> {
        let Some(data) = self.get(key).await? else {
            return Ok(None);
        };
        let len = data.len() as u64;
        let start = start.min(len);
        let end = end.min(len).max(start);
        Ok(Some(data.slice(start as usize..end as usize)))
    }

    /// Delete a blob by key.
    ///
    /// Returns `Ok(true)` when the key existed and was removed, `Ok(false)` when the
    /// key was not found.
    async fn delete(&self, key: &str) -> AppResult<bool>;

    /// Check whether a blob with the given key exists.
    async fn exists(&self, key: &str) -> AppResult<bool>;

    /// List all keys that start with `prefix`.
    ///
    /// The returned keys MUST NOT include the prefix itself (i.e. they are relative).
    async fn list(&self, prefix: &str) -> AppResult<Vec<String>>;

    /// The scheme prefix used by this backend (e.g. `"local"`).
    fn scheme(&self) -> &str;

    /// Remove the directory `dir_key` and every ancestor that is now empty,
    /// stopping at the backend root.
    ///
    /// Backends without a real directory hierarchy (object stores) keep the
    /// default no-op. Callers use this after deleting a blob so path-mirroring
    /// layouts do not leave empty folders behind.
    async fn remove_empty_dirs(&self, dir_key: &str) -> AppResult<()> {
        let _ = dir_key;
        Ok(())
    }

    /// Best-effort local filesystem path for a stored blob, when the backend
    /// keeps the bytes on local disk. Preview generation uses this to hand
    /// large files (videos, PDFs) directly to external tools without loading
    /// them into memory. `None` means the caller must read through `get`.
    fn local_path(&self, key: &str) -> Option<std::path::PathBuf> {
        let _ = key;
        None
    }

    /// List the *remote* copy of several backend-relative directories at once.
    ///
    /// Backends that keep a separate remote copy (FTP/FTPS) answer with one
    /// entry list per directory; a directory that does not exist remotely maps
    /// to an empty list. Plain local-disk backends return `Ok(None)`, which the
    /// UI understands as "this bucket has no cloud copy".
    ///
    /// The default implementation keeps local backends source-compatible.
    async fn remote_list_dirs(
        &self,
        dirs: &[String],
    ) -> AppResult<Option<HashMap<String, Vec<RemoteEntry>>>> {
        let _ = dirs;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    struct InMemoryBackend {
        store: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl InMemoryBackend {
        fn new() -> Self {
            Self {
                store: Arc::new(Mutex::new(HashMap::new())),
            }
        }
    }

    #[async_trait]
    impl StorageBackend for InMemoryBackend {
        async fn put(&self, key: &str, body: Bytes) -> AppResult<()> {
            self.store
                .lock()
                .await
                .insert(key.to_string(), body.to_vec());
            Ok(())
        }

        async fn get(&self, key: &str) -> AppResult<Option<Bytes>> {
            Ok(self
                .store
                .lock()
                .await
                .get(key)
                .map(|v| Bytes::from(v.clone())))
        }

        async fn delete(&self, key: &str) -> AppResult<bool> {
            Ok(self.store.lock().await.remove(key).is_some())
        }

        async fn exists(&self, key: &str) -> AppResult<bool> {
            Ok(self.store.lock().await.contains_key(key))
        }

        async fn list(&self, prefix: &str) -> AppResult<Vec<String>> {
            Ok(self
                .store
                .lock()
                .await
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }

        fn scheme(&self) -> &str {
            "memory"
        }
    }

    #[tokio::test]
    async fn test_put_and_get() {
        let backend = InMemoryBackend::new();
        let data = Bytes::from("hello world");

        backend.put("test/key", data.clone()).await.unwrap();
        let retrieved = backend.get("test/key").await.unwrap();
        assert_eq!(retrieved, Some(data));
    }

    #[tokio::test]
    async fn test_get_nonexistent() {
        let backend = InMemoryBackend::new();
        assert!(backend.get("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_existing() {
        let backend = InMemoryBackend::new();
        backend.put("k", Bytes::from("v")).await.unwrap();

        let deleted = backend.delete("k").await.unwrap();
        assert!(deleted);
        assert!(backend.get("k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_nonexistent() {
        let backend = InMemoryBackend::new();
        let deleted = backend.delete("missing").await.unwrap();
        assert!(!deleted);
    }

    #[tokio::test]
    async fn test_exists() {
        let backend = InMemoryBackend::new();
        assert!(!backend.exists("k").await.unwrap());

        backend.put("k", Bytes::from("v")).await.unwrap();
        assert!(backend.exists("k").await.unwrap());
    }

    #[tokio::test]
    async fn test_list_prefix() {
        let backend = InMemoryBackend::new();
        backend.put("a/1", Bytes::new()).await.unwrap();
        backend.put("a/2", Bytes::new()).await.unwrap();
        backend.put("b/1", Bytes::new()).await.unwrap();

        let mut keys = backend.list("a/").await.unwrap();
        keys.sort();
        assert_eq!(keys, vec!["a/1", "a/2"]);
    }

    #[tokio::test]
    async fn test_overwrite() {
        let backend = InMemoryBackend::new();
        backend.put("k", Bytes::from("v1")).await.unwrap();
        backend.put("k", Bytes::from("v2")).await.unwrap();

        let val = backend.get("k").await.unwrap().unwrap();
        assert_eq!(val, Bytes::from("v2"));
    }

    #[test]
    fn test_scheme() {
        let backend = InMemoryBackend::new();
        assert_eq!(backend.scheme(), "memory");
    }
}
