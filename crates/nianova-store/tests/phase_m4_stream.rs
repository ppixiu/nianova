//! Phase M4 tests for streaming atomic writes and streaming blob storage.

use std::cell::Cell;
use std::fs;
use std::io::{Read, Write};

use nianova_ext_sdk::{BlobRef, NianovaError, StorageBucket};
use nianova_store::{BlobStore, FsBlobStore, write_atomic, write_atomic_stream};
use tempfile::TempDir;

fn dir_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn patterned_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn write_atomic_stream_round_trip_overwrite_and_no_temp_leftovers() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("nested").join("deep").join("snapshot.bin");

    // 200 KiB payload crosses the internal 64 KiB BufWriter buffer boundary many times.
    let big = patterned_bytes(200 * 1024 + 37);
    let written = write_atomic_stream(&target, &mut |w: &mut dyn Write| {
        for chunk in big.chunks(4093) {
            w.write_all(chunk).map_err(NianovaError::Io)?;
        }
        Ok(true)
    })
    .unwrap();
    assert!(written);
    assert_eq!(fs::read(&target).unwrap(), big);
    assert_eq!(
        dir_entries(target.parent().unwrap()),
        vec!["snapshot.bin".to_string()],
        "no temporary files may remain after a committed write"
    );

    // Overwrite with shorter content must atomically replace, not append.
    let smaller = b"short replacement".to_vec();
    assert!(
        write_atomic_stream(&target, &mut |w| {
            w.write_all(&smaller).map_err(NianovaError::Io)?;
            Ok(true)
        })
        .unwrap()
    );
    assert_eq!(fs::read(&target).unwrap(), smaller);
    assert_eq!(dir_entries(target.parent().unwrap()).len(), 1);
}

#[test]
fn write_atomic_stream_false_or_err_preserves_old_file_and_cleans_temp() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("existing.bin");
    let original = patterned_bytes(100_000);
    fs::write(&target, &original).unwrap();

    // Ok(false): aborts commit, drops buffered + partially written bytes.
    let ok = write_atomic_stream(&target, &mut |w| {
        w.write_all(&patterned_bytes(150_000))
            .map_err(NianovaError::Io)?;
        w.write_all(b"tail").map_err(NianovaError::Io)?;
        Ok(false)
    })
    .unwrap();
    assert!(!ok, "Ok(false) from write_fn must propagate as Ok(false)");
    assert_eq!(fs::read(&target).unwrap(), original);
    assert_eq!(dir_entries(tmp.path()), vec!["existing.bin".to_string()]);

    // Err: propagates error, drops temp file without touching destination.
    let err = write_atomic_stream(&target, &mut |w| {
        w.write_all(&patterned_bytes(90_000))
            .map_err(NianovaError::Io)?;
        Err(NianovaError::Storage("simulated encoder failure".into()))
    })
    .unwrap_err();
    assert!(matches!(err, NianovaError::Storage(_)));
    assert_eq!(fs::read(&target).unwrap(), original);
    assert_eq!(dir_entries(tmp.path()), vec!["existing.bin".to_string()]);

    // Aborting a brand-new path must not create the target or leave temp files.
    let missing = tmp.path().join("never_created.bin");
    assert!(
        !write_atomic_stream(&missing, &mut |w| {
            w.write_all(b"partial").map_err(NianovaError::Io)?;
            Ok(false)
        })
        .unwrap()
    );
    assert!(!missing.exists());
    assert_eq!(dir_entries(tmp.path()), vec!["existing.bin".to_string()]);
}

#[test]
fn fs_blob_store_put_streaming_open_read_not_found_and_traversal() {
    let tmp = TempDir::new().unwrap();
    let store = FsBlobStore::new(tmp.path(), StorageBucket::Cache, "index").unwrap();

    // Missing key returns Ok(None) for both open_read and get.
    let ghost = BlobRef {
        bucket: StorageBucket::Cache,
        namespace: "index".to_string(),
        key: "ghost.bin".to_string(),
    };
    assert!(store.open_read(&ghost).unwrap().is_none());
    assert!(store.get(&ghost).unwrap().is_none());

    let payload = patterned_bytes(256 * 1024 + 11);
    let blob = store
        .put_streaming("snap.bin", &mut |w| {
            for chunk in payload.chunks(8192) {
                w.write_all(chunk).map_err(NianovaError::Io)?;
            }
            Ok(true)
        })
        .unwrap()
        .expect("committed streaming blob");

    let mut reader = store.open_read(&blob).unwrap().expect("blob exists");
    let mut read_back = Vec::new();
    reader.read_to_end(&mut read_back).unwrap();
    assert_eq!(read_back, payload);
    drop(reader);

    // put_streaming returning Ok(false) reports Ok(None) and keeps prior blob.
    let second = store
        .put_streaming("snap.bin", &mut |w| {
            w.write_all(b"corrupt partial").map_err(NianovaError::Io)?;
            Ok(false)
        })
        .unwrap();
    assert!(second.is_none());
    assert_eq!(store.get(&blob).unwrap().as_deref(), Some(&payload[..]));

    store.delete(&blob).unwrap();
    assert!(store.open_read(&blob).unwrap().is_none());

    // Traversal / invalid keys rejected before invoking producer closure.
    let blob_dir = tmp.path().join("index");
    for bad_key in [
        "..",
        "../escape.bin",
        "a/b.bin",
        "a\\b.bin",
        "CON",
        "C:evil",
    ] {
        let called = Cell::new(false);
        let err = store
            .put_streaming(bad_key, &mut |_w| {
                called.set(true);
                Ok(true)
            })
            .unwrap_err();
        assert!(
            matches!(err, NianovaError::InvalidKey(_)),
            "key {bad_key:?} should yield InvalidKey, got {err:?}"
        );
        assert!(
            !called.get(),
            "closure must not run for invalid key {bad_key:?}"
        );
        assert!(!tmp.path().join("escape.bin").exists());

        let bad_ref = BlobRef {
            bucket: StorageBucket::Cache,
            namespace: "index".to_string(),
            key: bad_key.to_string(),
        };
        assert!(
            store.open_read(&bad_ref).is_err(),
            "open_read must reject {bad_key:?}"
        );
    }

    // Cross-namespace BlobRef rejected with PermissionDenied on open_read.
    let cross = BlobRef {
        bucket: StorageBucket::Cache,
        namespace: "other-ns".to_string(),
        key: "snap.bin".to_string(),
    };
    assert!(matches!(
        store.open_read(&cross),
        Err(NianovaError::PermissionDenied(_))
    ));

    // Confirm no stray temp files anywhere in the namespace dir.
    assert_eq!(dir_entries(&blob_dir), Vec::<String>::new());
}

#[test]
fn persist_failure_on_existing_directory_cleans_temp_files() {
    let tmp = TempDir::new().unwrap();
    let dir_a = tmp.path().join("atomic_case");
    let dir_b = tmp.path().join("stream_case");
    fs::create_dir(&dir_a).unwrap();
    fs::create_dir(&dir_b).unwrap();

    let target_a = dir_a.join("snapshot.bin");
    let target_b = dir_b.join("snapshot.bin");
    fs::create_dir(&target_a).unwrap();
    fs::create_dir(&target_b).unwrap();

    // write_atomic persist onto an existing directory must fail and clean its temp file.
    let payload = patterned_bytes(200 * 1024 + 13);
    assert!(write_atomic(&target_a, &payload).is_err());
    assert!(target_a.is_dir());
    assert_eq!(dir_entries(&dir_a), vec!["snapshot.bin".to_string()]);

    // write_atomic_stream (Ok(true) commit path) persist failure must also clean up.
    assert!(
        write_atomic_stream(&target_b, &mut |w: &mut dyn Write| {
            w.write_all(&payload).map_err(NianovaError::Io)?;
            Ok(true)
        })
        .is_err()
    );
    assert!(target_b.is_dir());
    assert_eq!(dir_entries(&dir_b), vec!["snapshot.bin".to_string()]);
}
