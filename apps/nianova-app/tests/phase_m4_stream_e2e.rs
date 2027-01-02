//! Phase M4 end-to-end integration tests combining `FsBlobStore` with streaming
//! snapshot persistence and hydration.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nianova_ext_sdk::{BlobRef, FileCategory, NianovaError, StorageBucket};
use nianova_index::{ExclusionConfig, FallbackIndexEngine, SnapshotLoadStatus};
use nianova_store::{BlobStore, FsBlobStore};
use tempfile::TempDir;

fn make_fs_store(tmp: &Path) -> FsBlobStore {
    FsBlobStore::new(&tmp.join("cache"), StorageBucket::Cache, "index").unwrap()
}

fn wait_scan_idle(engine: &FallbackIndexEngine) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if !engine.stats().is_scanning {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for index scan");
}

fn snap_ref() -> BlobRef {
    BlobRef {
        bucket: StorageBucket::Cache,
        namespace: "index".to_owned(),
        key: "fallback-snapshot.bin".to_owned(),
    }
}

fn save_engine_to_blob(
    engine: &FallbackIndexEngine,
    blobs: &dyn BlobStore,
) -> nianova_ext_sdk::Result<()> {
    engine.persist_snapshot_stream(
        |wf| {
            blobs.put_streaming("fallback-snapshot.bin", wf)?;
            Ok(())
        },
        || blobs.delete(&snap_ref()),
    )
}

fn load_engine_from_blob(
    engine: &FallbackIndexEngine,
    blobs: &dyn BlobStore,
    roots: &[PathBuf],
) -> SnapshotLoadStatus {
    match blobs.open_read(&snap_ref()).unwrap() {
        Some(reader) => engine.load_snapshot_reader(reader, roots).unwrap(),
        None => panic!("expected snapshot blob to exist on disk"),
    }
}

#[test]
fn m4_full_stack_blob_store_and_engine_stream_round_trip() {
    let tmp = TempDir::new().unwrap();
    let scan_root = tmp.path().join("scan_root");
    fs::create_dir_all(scan_root.join("子目录")).unwrap();
    fs::write(
        scan_root.join("子目录").join("季度报告_alpha.txt"),
        b"contents",
    )
    .unwrap();
    fs::write(scan_root.join("普通_b.txt"), b"more data here").unwrap();

    let cfg = ExclusionConfig::default();
    let engine_a = FallbackIndexEngine::new(cfg.clone()).unwrap();
    engine_a.start_full_scan(vec![scan_root.clone()]);
    wait_scan_idle(&engine_a);
    assert!(!engine_a.stats().is_scanning);
    assert!(engine_a.is_snapshot_dirty());

    let blobs = make_fs_store(tmp.path());
    save_engine_to_blob(&engine_a, &blobs).unwrap();
    assert!(
        !engine_a.is_snapshot_dirty(),
        "streaming persist clears dirty flag"
    );

    let before_count = engine_a.stats().file_count;
    let before_dirs = engine_a.stats().dir_count;
    assert!(before_count >= 2);

    // Cold load via open_read + load_snapshot_reader into a fresh engine.
    let engine_b = FallbackIndexEngine::new(cfg.clone()).unwrap();
    let st = load_engine_from_blob(&engine_b, &blobs, std::slice::from_ref(&scan_root));
    match st {
        SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            ..
        } => {
            assert_eq!(file_count, before_count);
            assert_eq!(dir_count, before_dirs);
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    assert!(!engine_b.is_snapshot_dirty());

    let mru = std::collections::HashMap::new();
    let g = engine_b.next_query_gen();
    let (hits, _) = engine_b
        .search("jdbg", FileCategory::All, 10, &mru, g)
        .unwrap();
    assert!(hits.iter().any(|h| h.title == "季度报告_alpha.txt"));

    // Write failure via failing BlobStore -> engine stays dirty, existing blob intact.
    engine_a
        .apply_exclusion_config(ExclusionConfig {
            exclude_hidden: true,
            ..cfg.clone()
        })
        .unwrap();
    assert!(engine_a.is_snapshot_dirty());
    struct FailingBlobStore;
    impl BlobStore for FailingBlobStore {
        fn put(&self, _key: &str, _bytes: &[u8]) -> nianova_ext_sdk::Result<BlobRef> {
            Err(NianovaError::Storage("simulated put failure".into()))
        }
        fn get(&self, _blob: &BlobRef) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn delete(&self, _blob: &BlobRef) -> nianova_ext_sdk::Result<()> {
            Ok(())
        }
        fn clear(&self) -> nianova_ext_sdk::Result<u64> {
            Ok(0)
        }
        fn put_streaming(
            &self,
            _key: &str,
            wf: &mut dyn FnMut(&mut dyn Write) -> nianova_ext_sdk::Result<bool>,
        ) -> nianova_ext_sdk::Result<Option<BlobRef>> {
            let mut sink = Vec::new();
            let _ = wf(&mut sink)?;
            Err(NianovaError::Storage(
                "simulated disk full on commit".into(),
            ))
        }
    }
    let res = save_engine_to_blob(&engine_a, &FailingBlobStore);
    assert!(res.is_err());
    assert!(
        engine_a.is_snapshot_dirty(),
        "failed blob write must leave engine dirty"
    );

    // Original blob on disk is untouched and still loadable.
    let engine_c = FallbackIndexEngine::new(cfg).unwrap();
    assert!(matches!(
        load_engine_from_blob(&engine_c, &blobs, &[scan_root]),
        SnapshotLoadStatus::Loaded { .. }
    ));
    engine_a.stop();
    engine_b.stop();
    engine_c.stop();
}
