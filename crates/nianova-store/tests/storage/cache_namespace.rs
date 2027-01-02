//! Phase C1 acceptance tests for `AppStorage::cache_namespace_dir`.

use nianova_ext_sdk::{ExtensionStorage, NianovaError, StorageBucket};
use nianova_store::{
    AppDataPaths, AppStorage, BlobStore, DbHandle, KeyValueStore, RunMode, SqliteAppStorage,
    StorageInfo, StorageScope,
};

fn open_storage(tmp: &tempfile::TempDir) -> SqliteAppStorage {
    SqliteAppStorage::open(AppDataPaths {
        mode: RunMode::Custom,
        scope: StorageScope::User,
        root: tmp.path().to_path_buf(),
    })
    .expect("open SqliteAppStorage")
}

#[test]
fn cache_namespace_dir_creates_cache_subdirectory() {
    let tmp = tempfile::TempDir::new().unwrap();
    let storage = open_storage(&tmp);
    let dir = storage
        .cache_namespace_dir("index-mmap")
        .expect("index-mmap cache namespace is valid");
    let expected = tmp.path().join("cache").join("index-mmap");
    assert_eq!(dir, expected);
    assert!(
        dir.is_dir(),
        "cache namespace directory must be auto-created"
    );

    // Idempotent on repeated calls and preserves files already stored inside.
    let marker = dir.join("index-1.v5");
    std::fs::write(&marker, b"dummy").unwrap();
    let again = storage.cache_namespace_dir("index-mmap").unwrap();
    assert_eq!(again, expected);
    assert!(marker.exists());
}

#[test]
fn cache_namespace_dir_rejects_traversal_empty_and_reserved_names() {
    let tmp = tempfile::TempDir::new().unwrap();
    let storage = open_storage(&tmp);
    for bad in ["../escape", "", "CON"] {
        match storage.cache_namespace_dir(bad) {
            Err(NianovaError::InvalidKey(_)) => {}
            other => panic!("expected InvalidKey for {bad:?}, got {other:?}"),
        }
    }
    assert!(!tmp.path().join("escape").exists());
    assert!(!tmp.path().join("cache").join("CON").exists());
}

struct MockStorage {
    info: StorageInfo,
    db: DbHandle,
}

impl AppStorage for MockStorage {
    fn info(&self) -> &StorageInfo {
        &self.info
    }

    fn kv(&self, _namespace: &str) -> nianova_ext_sdk::Result<Box<dyn KeyValueStore>> {
        Err(NianovaError::Storage("kv unsupported in mock".into()))
    }

    fn blobs(
        &self,
        _bucket: StorageBucket,
        _namespace: &str,
    ) -> nianova_ext_sdk::Result<Box<dyn BlobStore>> {
        Err(NianovaError::Storage("blobs unsupported in mock".into()))
    }

    fn db(&self) -> &DbHandle {
        &self.db
    }

    fn for_extension(&self, _ext_id: &str) -> nianova_ext_sdk::Result<Box<dyn ExtensionStorage>> {
        Err(NianovaError::Storage("ext unsupported in mock".into()))
    }

    fn clear_bucket(&self, _bucket: StorageBucket) -> nianova_ext_sdk::Result<u64> {
        Ok(0)
    }
}

#[test]
fn default_cache_namespace_dir_on_custom_mock_returns_storage_error() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let db = DbHandle::open(&root.join("data").join("mock.db")).unwrap();
    let info = StorageInfo {
        mode: RunMode::Custom,
        scope: StorageScope::User,
        root_dir: root.clone(),
        db_path: root.join("data").join("mock.db"),
    };
    let mock = MockStorage { info, db };
    match mock.cache_namespace_dir("index-mmap") {
        Err(NianovaError::Storage(msg)) => assert!(!msg.is_empty()),
        other => panic!("expected NianovaError::Storage from default mock, got {other:?}"),
    }
}
