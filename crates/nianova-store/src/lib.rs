//! Unified storage service, path layout, KV/blob stores, and SQLite repositories.

pub mod atomic;
pub mod blob;
pub mod db;
pub mod kv;
pub mod paths;
pub mod service;

pub use atomic::{write_atomic, write_atomic_stream};
pub use blob::{BlobStore, FsBlobStore};
pub use db::{DbHandle, ExclusionRuleRecord, MruEntry};
pub use kv::{FileKeyValueStore, KeyValueStore};
pub use paths::{
    APP_ORG_NAME, APP_PRODUCT_ID, AppDataPaths, PORTABLE_DATA_DIR_NAME, PORTABLE_MARKER_FILES,
    RunMode, StorageScope, resolve_app_data_paths,
};
pub use service::{AppStorage, ScopedExtensionStorage, SqliteAppStorage, StorageInfo};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread;
    use std::time::Duration;

    use nianova_ext_sdk::{BlobRef, ExtBlobBucket, NianovaError, StorageBucket};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn test_paths(dir: &TempDir) -> AppDataPaths {
        AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        }
    }

    #[test]
    fn resolve_paths_priority_and_portable_detection() {
        let exe_tmp = TempDir::new().unwrap();
        let installed_tmp = TempDir::new().unwrap();
        let custom_tmp = TempDir::new().unwrap();

        // Installed fallback
        let installed = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap();
        assert_eq!(installed.mode, RunMode::Installed);
        assert_eq!(installed.mode.label(), "安装模式");
        assert_eq!(
            installed.root,
            installed_tmp.path().join(APP_ORG_NAME).join(APP_PRODUCT_ID)
        );

        // Missing installed base dir errors cleanly
        let missing_base = resolve_app_data_paths(exe_tmp.path(), None, None, StorageScope::User);
        assert!(matches!(missing_base, Err(NianovaError::Storage(_))));

        // Marker file enables Portable mode in User scope
        let marker = exe_tmp.path().join("portable");
        fs::write(&marker, "").unwrap();
        let portable = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap();
        assert_eq!(portable.mode, RunMode::Portable);
        assert_eq!(portable.mode.label(), "便携模式");
        assert_eq!(portable.root, exe_tmp.path().join(PORTABLE_DATA_DIR_NAME));

        // Machine scope ignores portable marker
        let machine = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::Machine,
        )
        .unwrap();
        assert_eq!(machine.mode, RunMode::Installed);
        assert_eq!(machine.scope, StorageScope::Machine);
        assert_eq!(
            machine.root,
            installed_tmp.path().join(APP_ORG_NAME).join(APP_PRODUCT_ID)
        );

        // Custom overrides Portable and Installed
        let custom = resolve_app_data_paths(
            exe_tmp.path(),
            Some(custom_tmp.path()),
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap();
        assert_eq!(custom.mode, RunMode::Custom);
        assert_eq!(custom.mode.label(), "自定义模式");
        assert_eq!(custom.root, custom_tmp.path());

        // Hidden .portable marker file triggers Portable mode
        fs::remove_file(&marker).unwrap();
        let dot_marker = exe_tmp.path().join(".portable");
        fs::write(&dot_marker, "").unwrap();
        let portable_dot = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap();
        assert_eq!(portable_dot.mode, RunMode::Portable);

        // Existing nianova-data dir triggers Portable mode even without marker file
        fs::remove_file(&dot_marker).unwrap();
        let data_dir = exe_tmp.path().join(PORTABLE_DATA_DIR_NAME);
        fs::create_dir(&data_dir).unwrap();
        let portable_existing = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap();
        assert_eq!(portable_existing.mode, RunMode::Portable);
        assert_eq!(portable_existing.root, data_dir);

        // Regular file named nianova-data without a marker file errors in User scope
        fs::remove_dir(&data_dir).unwrap();
        fs::write(&data_dir, b"not a directory").unwrap();
        let err = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::User,
        )
        .unwrap_err();
        assert!(matches!(err, NianovaError::Storage(_)));

        // Machine scope still ignores non-dir nianova-data in exe_dir
        let machine_with_file = resolve_app_data_paths(
            exe_tmp.path(),
            None,
            Some(installed_tmp.path()),
            StorageScope::Machine,
        )
        .unwrap();
        assert_eq!(machine_with_file.mode, RunMode::Installed);
    }

    #[test]
    fn ensure_dirs_creates_layout_and_portable_error_is_explicit() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        paths.ensure_dirs().unwrap();

        for bucket in [
            StorageBucket::Config,
            StorageBucket::Data,
            StorageBucket::Cache,
            StorageBucket::Logs,
            StorageBucket::Temp,
        ] {
            assert!(paths.bucket_dir(bucket).is_dir());
        }
        assert!(paths.root.join("extensions").is_dir());
        assert_eq!(
            paths.db_path(),
            paths.bucket_dir(StorageBucket::Data).join("nianova.db")
        );
        assert_eq!(
            paths.extension_dir("official.calc").unwrap(),
            paths.root.join("extensions").join("official.calc")
        );
        assert!(matches!(
            paths.extension_dir("../escape"),
            Err(NianovaError::InvalidKey(_))
        ));

        // Probe file must be cleaned up
        let temp_entries: Vec<_> = fs::read_dir(paths.bucket_dir(StorageBucket::Temp))
            .unwrap()
            .collect();
        assert!(temp_entries.is_empty());

        // Portable mode fails loudly when root cannot be created as a directory
        let blocked = tmp.path().join("blocked-portable");
        fs::write(&blocked, b"not a directory").unwrap();
        let portable = AppDataPaths {
            mode: RunMode::Portable,
            scope: StorageScope::User,
            root: blocked,
        };
        let err = portable.ensure_dirs().unwrap_err();
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            matches!(err, NianovaError::Storage(_)) && msg.contains("portable"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn write_atomic_creates_parent_and_overwrites_cleanly() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("nested").join("config.json");

        write_atomic(&target, br#"{"v":1}"#).unwrap();
        assert_eq!(fs::read(&target).unwrap(), br#"{"v":1}"#);

        write_atomic(&target, br#"{"v":2,"ok":true}"#).unwrap();
        assert_eq!(fs::read(&target).unwrap(), br#"{"v":2,"ok":true}"#);

        // No leftover temp files in parent directory
        let files: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn kv_store_round_trip_and_reload_persistence() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");

        let kv = FileKeyValueStore::open(&config_dir, "app.settings").unwrap();
        assert_eq!(kv.get_json("theme").unwrap(), None);

        kv.set_json("theme", json!("teal")).unwrap();
        kv.set_json("max_results", json!(50)).unwrap();
        assert_eq!(kv.get_json("theme").unwrap(), Some(json!("teal")));

        // Reload from disk verifies persistence
        let reloaded = FileKeyValueStore::open(&config_dir, "app.settings").unwrap();
        assert_eq!(reloaded.get_json("theme").unwrap(), Some(json!("teal")));
        assert_eq!(reloaded.get_json("max_results").unwrap(), Some(json!(50)));

        reloaded.remove("theme").unwrap();
        let after_remove = FileKeyValueStore::open(&config_dir, "app.settings").unwrap();
        assert_eq!(after_remove.get_json("theme").unwrap(), None);
        assert_eq!(
            after_remove.get_json("max_results").unwrap(),
            Some(json!(50))
        );

        assert!(matches!(
            FileKeyValueStore::open(&config_dir, "../bad"),
            Err(NianovaError::InvalidKey(_))
        ));
    }

    #[test]
    fn blob_store_round_trip_cross_namespace_and_traversal_rejection() {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("data");

        let store_a = FsBlobStore::new(&data_dir, StorageBucket::Data, "official.a").unwrap();
        let store_b = FsBlobStore::new(&data_dir, StorageBucket::Data, "official.b").unwrap();

        let blob = store_a.put("thumb-1.png", b"png-bytes").unwrap();
        assert_eq!(
            store_a.get(&blob).unwrap().as_deref(),
            Some(&b"png-bytes"[..])
        );

        // Cross-namespace access must be rejected
        assert!(matches!(
            store_b.get(&blob),
            Err(NianovaError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_b.delete(&blob),
            Err(NianovaError::PermissionDenied(_))
        ));

        // Wrong bucket must be rejected
        let wrong_bucket = BlobRef {
            bucket: StorageBucket::Cache,
            namespace: "official.a".into(),
            key: "thumb-1.png".into(),
        };
        assert!(matches!(
            store_a.get(&wrong_bucket),
            Err(NianovaError::PermissionDenied(_))
        ));

        // Path traversal and Windows reserved names must be rejected
        for bad_key in ["..", "a/b", "a\\b", "CON", "COM1.txt", "C:evil"] {
            assert!(
                matches!(store_a.put(bad_key, b"x"), Err(NianovaError::InvalidKey(_))),
                "expected InvalidKey for {bad_key:?}"
            );
        }

        // Delete & clear
        store_a.delete(&blob).unwrap();
        assert_eq!(store_a.get(&blob).unwrap(), None);

        store_a.put("one.bin", b"1234").unwrap();
        store_a.put("two.bin", b"567890").unwrap();
        assert_eq!(store_a.clear().unwrap(), 10);
        assert_eq!(store_a.clear().unwrap(), 0);
    }

    #[test]
    fn extension_storage_isolates_settings_and_blobs() {
        let tmp = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(test_paths(&tmp)).unwrap();

        let ext_a = storage.for_extension("official.alpha").unwrap();
        let ext_b = storage.for_extension("official.beta").unwrap();

        ext_a.set_setting_json("enabled", json!(true)).unwrap();
        assert_eq!(
            ext_a.get_setting_json("enabled").unwrap(),
            Some(json!(true))
        );
        assert_eq!(ext_b.get_setting_json("enabled").unwrap(), None);

        let blob_a = ext_a
            .put_blob(ExtBlobBucket::Data, "snap.png", b"secret-a")
            .unwrap();
        assert_eq!(
            ext_a.get_blob(&blob_a).unwrap().as_deref(),
            Some(&b"secret-a"[..])
        );
        assert!(matches!(
            ext_b.get_blob(&blob_a),
            Err(NianovaError::PermissionDenied(_))
        ));
        assert!(matches!(
            ext_b.delete_blob(&blob_a),
            Err(NianovaError::PermissionDenied(_))
        ));

        // Disallowed bucket rejected even for matching namespace
        let config_ref = BlobRef {
            bucket: StorageBucket::Config,
            namespace: "official.alpha".into(),
            key: "cfg.json".into(),
        };
        assert!(matches!(
            ext_a.get_blob(&config_ref),
            Err(NianovaError::PermissionDenied(_))
        ));

        // Files must live inside extensions/<ext_id>/{data,cache}
        let expected_path = tmp
            .path()
            .join("extensions")
            .join("official.alpha")
            .join("data")
            .join("snap.png");
        assert!(expected_path.is_file());
    }

    #[test]
    fn for_extension_caches_handles_without_recreating_dirs() {
        let tmp = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(test_paths(&tmp)).unwrap();

        let ext1 = storage.for_extension("official.cached").unwrap();
        let data_dir = tmp
            .path()
            .join("extensions")
            .join("official.cached")
            .join("data");
        assert!(data_dir.is_dir());

        // Remove data_dir; a cached lookup must not call fs::create_dir_all again.
        fs::remove_dir(&data_dir).unwrap();
        let ext2 = storage.for_extension("official.cached").unwrap();
        assert!(!data_dir.exists());

        ext1.set_setting_json("count", json!(42)).unwrap();
        assert_eq!(ext2.get_setting_json("count").unwrap(), Some(json!(42)));
    }

    #[test]
    fn db_migrations_idempotency_mru_and_exclusions() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data").join("nianova.db");

        let db = DbHandle::open(&db_path).unwrap();
        assert_eq!(db.schema_version().unwrap(), 2);
        let journal_mode: String = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        // Re-opening must be idempotent
        let db2 = DbHandle::open(&db_path).unwrap();
        assert_eq!(db2.schema_version().unwrap(), 2);

        // App settings CRUD
        db2.set_app_setting("ui.theme", &json!("sakura")).unwrap();
        assert_eq!(
            db2.get_app_setting("ui.theme").unwrap(),
            Some(json!("sakura"))
        );
        db2.delete_app_setting("ui.theme").unwrap();
        assert_eq!(db2.get_app_setting("ui.theme").unwrap(), None);

        // MRU upsert increments open_count and orders by last_opened_at DESC
        db2.record_mru_open("C:\\a.txt", "a.txt", "document")
            .unwrap();
        thread::sleep(Duration::from_millis(15));
        db2.record_mru_open("C:\\b.exe", "b.exe", "app").unwrap();
        thread::sleep(Duration::from_millis(15));
        db2.record_mru_open("C:\\a.txt", "a-renamed.txt", "document")
            .unwrap();

        let mru = db2.list_mru(10).unwrap();
        assert_eq!(mru.len(), 2);
        assert_eq!(mru[0].path, "C:\\a.txt");
        assert_eq!(mru[0].title, "a-renamed.txt");
        assert_eq!(mru[0].open_count, 2);
        assert_eq!(mru[1].path, "C:\\b.exe");
        assert_eq!(mru[1].open_count, 1);
        assert_eq!(db2.list_mru(1).unwrap().len(), 1);
        assert!(db2.list_mru(0).unwrap().is_empty());

        // Exclusion rules replace/list
        let initial = vec![ExclusionRuleRecord {
            id: "r1".into(),
            kind: "glob".into(),
            pattern: "**/node_modules".into(),
            enabled: true,
            source_pack: Some("dev".into()),
            created_at: 100,
        }];
        db2.replace_exclusion_rules(&initial).unwrap();
        assert_eq!(db2.list_exclusion_rules().unwrap(), initial);

        let replaced = vec![
            ExclusionRuleRecord {
                id: "r2".into(),
                kind: "ext".into(),
                pattern: ".tmp".into(),
                enabled: false,
                source_pack: None,
                created_at: 200,
            },
            ExclusionRuleRecord {
                id: "r3".into(),
                kind: "dir".into(),
                pattern: "C:\\Windows".into(),
                enabled: true,
                source_pack: Some("system".into()),
                created_at: 300,
            },
        ];
        db2.replace_exclusion_rules(&replaced).unwrap();
        assert_eq!(db2.list_exclusion_rules().unwrap(), replaced);
    }

    #[test]
    fn app_storage_clear_bucket_allows_only_rebuildable_buckets() {
        let tmp = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(test_paths(&tmp)).unwrap();

        let cache_blobs = storage.blobs(StorageBucket::Cache, "thumbs").unwrap();
        cache_blobs.put("img.png", b"12345").unwrap();

        let temp_file = tmp.path().join("temp").join("nested").join("scratch.bin");
        write_atomic(&temp_file, b"abcd").unwrap();

        let log_file = tmp.path().join("logs").join("app.log");
        write_atomic(&log_file, b"123").unwrap();

        let reclaimed_cache = storage.clear_bucket(StorageBucket::Cache).unwrap();
        assert_eq!(reclaimed_cache, 5);
        assert!(tmp.path().join("cache").is_dir());

        let reclaimed_temp = storage.clear_bucket(StorageBucket::Temp).unwrap();
        assert_eq!(reclaimed_temp, 4);
        assert!(tmp.path().join("temp").is_dir());

        let reclaimed_logs = storage.clear_bucket(StorageBucket::Logs).unwrap();
        assert_eq!(reclaimed_logs, 3);
        assert!(tmp.path().join("logs").is_dir());

        // Protected buckets must be rejected
        assert!(matches!(
            storage.clear_bucket(StorageBucket::Config),
            Err(NianovaError::PermissionDenied(_))
        ));
        assert!(matches!(
            storage.clear_bucket(StorageBucket::Data),
            Err(NianovaError::PermissionDenied(_))
        ));

        // Repeated clear cycles across rebuildable buckets must stay stable (no Error 145).
        for round in 0..8u32 {
            for bucket in [
                StorageBucket::Cache,
                StorageBucket::Temp,
                StorageBucket::Logs,
            ] {
                let blobs = storage.blobs(bucket, "repeated").unwrap();
                let key = format!("blob-{round}.bin");
                blobs.put(&key, b"payload").unwrap();
                assert!(storage.clear_bucket(bucket).is_ok());
                assert_eq!(storage.clear_bucket(bucket).unwrap(), 0);
            }
        }

        // Shared KV handle across calls preserves concurrent updates
        let kv1 = storage.kv("app").unwrap();
        let kv2 = storage.kv("app").unwrap();
        kv1.set_json("a", json!(1)).unwrap();
        kv2.set_json("b", json!(2)).unwrap();
        assert_eq!(kv1.get_json("b").unwrap(), Some(json!(2)));
        assert_eq!(kv2.get_json("a").unwrap(), Some(json!(1)));

        // Info diagnostics match paths
        assert_eq!(storage.info().mode, RunMode::Custom);
        assert_eq!(storage.info().scope, StorageScope::User);
        assert_eq!(storage.info().root_dir, tmp.path());
    }
}
#[test]
fn volume_history_does_not_follow_drive_letter() {
    let temp = tempfile::tempdir().unwrap();
    let db = crate::DbHandle::open(&temp.path().join("history.sqlite3")).unwrap();
    db.record_mru_open("E:/old.txt", "old", "file").unwrap();
    db.record_mru_with_volume(
        "E:/docs/item.txt",
        "A",
        "file",
        Some("volume-a"),
        "docs/item.txt",
    )
    .unwrap();
    db.record_mru_with_volume(
        "F:/docs/item.txt",
        "A",
        "file",
        Some("volume-a"),
        "docs/item.txt",
    )
    .unwrap();
    db.record_mru_with_volume(
        "E:/docs/item.txt",
        "B",
        "file",
        Some("volume-b"),
        "docs/item.txt",
    )
    .unwrap();
    let rows = db.list_mru(10).unwrap();
    assert_eq!(rows.len(), 3);
    let a = rows
        .iter()
        .find(|row| row.volume_key.as_deref() == Some("volume-a"))
        .unwrap();
    assert_eq!(a.open_count, 2);
    assert_eq!(a.path, "F:/docs/item.txt");
    assert_eq!(a.key_path, "docs/item.txt");
    let b = rows
        .iter()
        .find(|row| row.volume_key.as_deref() == Some("volume-b"))
        .unwrap();
    assert_eq!(b.open_count, 1);
    assert!(
        rows.iter()
            .any(|row| row.volume_key.is_none() && row.path == "E:/old.txt")
    );
}
