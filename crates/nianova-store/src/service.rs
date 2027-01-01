//! Unified application storage service and sandboxed extension storage view.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use nianova_ext_sdk::{
    BlobRef, ExtBlobBucket, ExtensionStorage, NianovaError, Result, StorageBucket,
    validate_namespaced_id,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::blob::{BlobStore, FsBlobStore, clear_dir_contents};
use crate::db::DbHandle;
use crate::kv::{FileKeyValueStore, KeyValueStore};
use crate::paths::{AppDataPaths, RunMode, StorageScope};

/// Read-only runtime storage diagnostics exposed to UI and logging setup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageInfo {
    pub mode: RunMode,
    pub scope: StorageScope,
    pub root_dir: PathBuf,
    pub db_path: PathBuf,
}

impl StorageInfo {
    /// Resolve host-owned bucket paths using the same layout as the storage backend.
    pub fn bucket_dir(&self, bucket: StorageBucket) -> PathBuf {
        AppDataPaths {
            mode: self.mode,
            scope: self.scope,
            root: self.root_dir.clone(),
        }
        .bucket_dir(bucket)
    }
}

/// Unified storage entry point for core services and UI.
pub trait AppStorage: Send + Sync {
    fn info(&self) -> &StorageInfo;
    fn kv(&self, namespace: &str) -> Result<Box<dyn KeyValueStore>>;
    fn blobs(&self, bucket: StorageBucket, namespace: &str) -> Result<Box<dyn BlobStore>>;
    fn db(&self) -> &DbHandle;
    fn for_extension(&self, ext_id: &str) -> Result<Box<dyn ExtensionStorage>>;
    fn clear_bucket(&self, bucket: StorageBucket) -> Result<u64>;

    /// Returns (creating if needed) the host-managed cache directory `<cache>/<namespace>`.
    ///
    /// Default implementation rejects the request so test mocks need not implement it.
    fn cache_namespace_dir(&self, namespace: &str) -> Result<PathBuf> {
        Err(NianovaError::Storage(format!(
            "cache namespace directories are not supported by this AppStorage implementation (namespace: {namespace})"
        )))
    }
}

/// Default [`AppStorage`] backed by JSON KV files, filesystem blobs, and SQLite.
pub struct SqliteAppStorage {
    paths: AppDataPaths,
    info: StorageInfo,
    db: DbHandle,
    kv_cache: Mutex<HashMap<String, FileKeyValueStore>>,
    ext_cache: Mutex<HashMap<String, Arc<ScopedExtensionStorage>>>,
}

impl SqliteAppStorage {
    /// Initializes storage directories, verifies writability, and opens SQLite.
    pub fn open(paths: AppDataPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        let db_path = paths.db_path();
        let db = DbHandle::open(&db_path)?;
        let info = StorageInfo {
            mode: paths.mode,
            scope: paths.scope,
            root_dir: paths.root.clone(),
            db_path,
        };
        Ok(Self {
            paths,
            info,
            db,
            kv_cache: Mutex::new(HashMap::new()),
            ext_cache: Mutex::new(HashMap::new()),
        })
    }
}

impl AppStorage for SqliteAppStorage {
    fn info(&self) -> &StorageInfo {
        &self.info
    }

    fn kv(&self, namespace: &str) -> Result<Box<dyn KeyValueStore>> {
        validate_namespaced_id(namespace)?;
        let mut cache = self.kv_cache.lock();
        if let Some(existing) = cache.get(namespace) {
            return Ok(Box::new(existing.clone()));
        }
        let store =
            FileKeyValueStore::open(&self.paths.bucket_dir(StorageBucket::Config), namespace)?;
        cache.insert(namespace.to_string(), store.clone());
        Ok(Box::new(store))
    }

    fn blobs(&self, bucket: StorageBucket, namespace: &str) -> Result<Box<dyn BlobStore>> {
        let store = FsBlobStore::new(&self.paths.bucket_dir(bucket), bucket, namespace)?;
        Ok(Box::new(store))
    }

    fn db(&self) -> &DbHandle {
        &self.db
    }

    fn for_extension(&self, ext_id: &str) -> Result<Box<dyn ExtensionStorage>> {
        let ext_dir = self.paths.extension_dir(ext_id)?;
        let mut cache = self.ext_cache.lock();
        if let Some(existing) = cache.get(ext_id) {
            return Ok(Box::new(SharedExtensionStorage(Arc::clone(existing))));
        }
        let data_dir = ext_dir.join("data");
        let cache_dir = ext_dir.join("cache");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&cache_dir)?;
        let scoped = Arc::new(ScopedExtensionStorage::new(
            ext_id.to_string(),
            data_dir,
            cache_dir,
            self.db.clone(),
        )?);
        cache.insert(ext_id.to_string(), Arc::clone(&scoped));
        Ok(Box::new(SharedExtensionStorage(scoped)))
    }

    fn clear_bucket(&self, bucket: StorageBucket) -> Result<u64> {
        match bucket {
            StorageBucket::Cache | StorageBucket::Temp | StorageBucket::Logs => {
                let reclaimed = clear_dir_contents(&self.paths.bucket_dir(bucket))?;
                tracing::debug!(
                    ?bucket,
                    reclaimed_bytes = reclaimed,
                    "cleared storage bucket"
                );
                Ok(reclaimed)
            }
            StorageBucket::Config | StorageBucket::Data => Err(NianovaError::PermissionDenied(
                format!("clearing protected storage bucket {bucket:?} is not allowed"),
            )),
        }
    }

    fn cache_namespace_dir(&self, namespace: &str) -> Result<PathBuf> {
        validate_namespaced_id(namespace)?;
        let dir = self.paths.bucket_dir(StorageBucket::Cache).join(namespace);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

/// Extension-scoped storage view sandboxed to `extensions/<ext_id>/{data,cache}`
/// and the extension's own rows in `ext_settings`.
pub struct ScopedExtensionStorage {
    ext_id: String,
    data_blobs: FsBlobStore,
    cache_blobs: FsBlobStore,
    db: DbHandle,
}

impl ScopedExtensionStorage {
    fn new(ext_id: String, data_dir: PathBuf, cache_dir: PathBuf, db: DbHandle) -> Result<Self> {
        let data_blobs = FsBlobStore::new_scoped(data_dir, StorageBucket::Data, &ext_id)?;
        let cache_blobs = FsBlobStore::new_scoped(cache_dir, StorageBucket::Cache, &ext_id)?;
        Ok(Self {
            ext_id,
            data_blobs,
            cache_blobs,
            db,
        })
    }

    fn blob_store_for_bucket(&self, bucket: StorageBucket) -> Result<&FsBlobStore> {
        match bucket {
            StorageBucket::Data => Ok(&self.data_blobs),
            StorageBucket::Cache => Ok(&self.cache_blobs),
            _ => Err(NianovaError::PermissionDenied(format!(
                "extension {:?} cannot access storage bucket {bucket:?}",
                self.ext_id
            ))),
        }
    }
}

impl ExtensionStorage for ScopedExtensionStorage {
    fn get_setting_json(&self, key: &str) -> Result<Option<Value>> {
        self.db.get_ext_setting(&self.ext_id, key)
    }

    fn set_setting_json(&self, key: &str, value: Value) -> Result<()> {
        self.db.set_ext_setting(&self.ext_id, key, &value)
    }

    fn remove_setting(&self, key: &str) -> Result<()> {
        self.db.delete_ext_setting(&self.ext_id, key)
    }

    fn put_blob(&self, bucket: ExtBlobBucket, key: &str, bytes: &[u8]) -> Result<BlobRef> {
        match bucket {
            ExtBlobBucket::Data => self.data_blobs.put(key, bytes),
            ExtBlobBucket::Cache => self.cache_blobs.put(key, bytes),
        }
    }

    fn get_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        self.blob_store_for_bucket(blob.bucket)?.get(blob)
    }

    fn delete_blob(&self, blob: &BlobRef) -> Result<()> {
        self.blob_store_for_bucket(blob.bucket)?.delete(blob)
    }
}

struct SharedExtensionStorage(Arc<ScopedExtensionStorage>);

impl ExtensionStorage for SharedExtensionStorage {
    fn get_setting_json(&self, key: &str) -> Result<Option<Value>> {
        self.0.get_setting_json(key)
    }

    fn set_setting_json(&self, key: &str, value: Value) -> Result<()> {
        self.0.set_setting_json(key, value)
    }

    fn remove_setting(&self, key: &str) -> Result<()> {
        self.0.remove_setting(key)
    }

    fn put_blob(&self, bucket: ExtBlobBucket, key: &str, bytes: &[u8]) -> Result<BlobRef> {
        self.0.put_blob(bucket, key, bytes)
    }

    fn get_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        self.0.get_blob(blob)
    }

    fn delete_blob(&self, blob: &BlobRef) -> Result<()> {
        self.0.delete_blob(blob)
    }
}
