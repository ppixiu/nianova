//! Phase M4 end-to-end integration tests combining `FsBlobStore` with streaming
//! snapshot persistence and hydration, plus a 1,000,000-entry release benchmark.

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

#[cfg(windows)]
fn process_mem_bytes() -> (u64, u64) {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            pmc: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
    }
    unsafe {
        let mut pmc: ProcessMemoryCounters = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) == 0 {
            return (0, 0);
        }
        (pmc.working_set_size as u64, pmc.pagefile_usage as u64)
    }
}

/// Runs `f` on the current thread while a helper thread samples process WS and
/// Private Bytes (pagefile usage) every 3 ms to capture true operation peaks.
struct MemTrace {
    base: (u64, u64),
    peak: (u64, u64),
    end: (u64, u64),
    elapsed: Duration,
}

#[cfg(windows)]
fn measure_with_peaks<T>(f: impl FnOnce() -> T) -> (T, MemTrace) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(std::sync::Mutex::new(process_mem_bytes()));
    let s2 = Arc::clone(&stop);
    let p2 = Arc::clone(&peak);
    let sampler = std::thread::spawn(move || {
        while !s2.load(Ordering::Acquire) {
            let m = process_mem_bytes();
            {
                let mut g = p2.lock().unwrap();
                g.0 = g.0.max(m.0);
                g.1 = g.1.max(m.1);
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    });
    let base = process_mem_bytes();
    let t0 = Instant::now();
    let result = f();
    let elapsed = t0.elapsed();
    let end = process_mem_bytes();
    stop.store(true, Ordering::Release);
    let _ = sampler.join();
    let pk = *peak.lock().unwrap();
    (
        result,
        MemTrace {
            base,
            peak: (pk.0.max(base.0), pk.1.max(base.1)),
            end,
            elapsed,
        },
    )
}

fn build_1m_v4_bytes(real_root: &Path) -> Vec<u8> {
    const DIR_COUNT: u32 = 100_000;
    const FILE_COUNT: u32 = 900_000;

    // Produce a real tiny v4 snapshot over `real_root` to borrow canonical header fields.
    let seed_engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
    seed_engine.start_full_scan(vec![real_root.to_path_buf()]);
    wait_scan_idle(&seed_engine);
    let mut seed_bytes = Vec::new();
    seed_engine
        .persist_snapshot_stream(
            |wf| {
                assert!(wf(&mut seed_bytes)?);
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
    seed_engine.stop();

    let mut p = 28usize;
    for _ in 0..3 {
        let count = u32::from_le_bytes(seed_bytes[p..p + 4].try_into().unwrap()) as usize;
        p += 4;
        for _ in 0..count {
            let l = u32::from_le_bytes(seed_bytes[p..p + 4].try_into().unwrap()) as usize;
            p += 4 + l;
        }
    }

    let mut out = seed_bytes[..p].to_vec();
    out.extend_from_slice(&100u64.to_le_bytes()); // next_id
    out.push(0u8); // has_meta = 0 (USN mode)

    let root_name = "m4_root";
    let mut pool = String::with_capacity(48 * 1024 * 1024);
    let dir0_off = pool.len() as u32;
    pool.push_str(root_name);
    let mut dir_spans = Vec::with_capacity(DIR_COUNT as usize);
    dir_spans.push((dir0_off, root_name.len() as u16));
    for j in 1..DIR_COUNT {
        let name = format!("目录d_{j:05}");
        let off = pool.len() as u32;
        pool.push_str(&name);
        dir_spans.push((off, name.len() as u16));
    }
    let mut file_spans = Vec::with_capacity(FILE_COUNT as usize);
    for i in 0..FILE_COUNT {
        let name = format!("季度报告_文档_{i:06}_m4bench.docx");
        let off = pool.len() as u32;
        pool.push_str(&name);
        file_spans.push((off, name.len() as u16));
    }
    let pool_len = pool.len() as u32;
    out.extend_from_slice(&pool_len.to_le_bytes());
    out.extend_from_slice(&DIR_COUNT.to_le_bytes());
    out.extend_from_slice(&FILE_COUNT.to_le_bytes());
    out.extend_from_slice(pool.as_bytes());
    drop(pool);

    // Dir records: 11 bytes each (parent, off, len, flags).
    out.extend_from_slice(&u32::MAX.to_le_bytes());
    out.extend_from_slice(&dir0_off.to_le_bytes());
    out.extend_from_slice(&(root_name.len() as u16).to_le_bytes());
    out.push(0);
    for &(off, len) in &dir_spans[1..] {
        out.extend_from_slice(&0u32.to_le_bytes()); // parent = dir 0
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.push(0);
    }

    // File records: 12 bytes fixed each (parent, off, len, category=Document(2), flags=0).
    for (i, &(off, len)) in file_spans.iter().enumerate() {
        let parent = (i % 99_999) as u32 + 1;
        out.extend_from_slice(&parent.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.push(2);
        out.push(0);
    }
    // Sparse created_ts: 0 entries.
    out.extend_from_slice(&0u32.to_le_bytes());
    assert!(
        out.len() < 128 * 1024 * 1024,
        "1M fixture must fit 128 MiB cap"
    );
    out
}

#[cfg(windows)]
#[test]
#[ignore = "1M-entry release benchmark; run explicitly with --release --ignored"]
fn m4_million_stream_snapshot_release_benchmark() {
    const MIB: f64 = 1024.0 * 1024.0;
    let tmp = TempDir::new().unwrap();
    let blobs = make_fs_store(tmp.path());
    let root = tmp.path().join("m4_bench_root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("seed_marker.txt"), b"seed").unwrap();

    // 1) Build seed 1M v4 stream and write via FsBlobStore::put_streaming.
    let synth_t0 = Instant::now();
    let bytes_1m = build_1m_v4_bytes(&root);
    let synth_ms = synth_t0.elapsed().as_secs_f64() * 1000.0;
    let raw_vec_bytes = bytes_1m.len() as u64;

    let put_t0 = Instant::now();
    let seed_blob = blobs
        .put_streaming("seed_1m.bin", &mut |w: &mut dyn Write| {
            w.write_all(&bytes_1m).map_err(NianovaError::Io)?;
            Ok(true)
        })
        .unwrap()
        .expect("seed 1M blob committed");
    let seed_put_ms = put_t0.elapsed().as_secs_f64() * 1000.0;
    drop(bytes_1m);
    println!(
        "[1M setup] synth_ms={synth_ms:.2} raw_bytes={raw_vec_bytes} put_streaming_seed_ms={seed_put_ms:.2}"
    );

    // 2) Cold load #1 via open_read + load_snapshot_reader (also populates engine_a).
    let engine_a = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
    let roots_a = vec![root.clone()];
    let (st_a, trace_seed) = {
        let reader = blobs.open_read(&seed_blob).unwrap().unwrap();
        measure_with_peaks(|| engine_a.load_snapshot_reader(reader, &roots_a).unwrap())
    };
    assert!(
        matches!(st_a, SnapshotLoadStatus::Loaded { .. }),
        "seed load: {st_a:?}"
    );

    let (file_before, dir_before, est_before) =
        engine_a.with_store(|s| (s.file_count(), s.dir_count(), s.estimated_bytes()));
    assert_eq!(file_before, 900_000);
    assert_eq!(dir_before, 100_000);

    // 3) Dirty engine_a without changing live entries, then save via persist_snapshot_stream
    //    into FsBlobStore::put_streaming and measure time and peak memory.
    engine_a
        .apply_exclusion_config(ExclusionConfig {
            exclude_hidden: true,
            ..ExclusionConfig::default()
        })
        .unwrap();
    assert!(engine_a.is_snapshot_dirty());
    let (file_pre_save, dir_pre_save, est_pre_save) =
        engine_a.with_store(|s| (s.file_count(), s.dir_count(), s.estimated_bytes()));
    assert_eq!((file_pre_save, dir_pre_save), (900_000, 100_000));

    assert_eq!(
        est_pre_save, est_before,
        "non-pruning dirty must keep store footprint identical"
    );
    let (save_res, trace_save) = measure_with_peaks(|| save_engine_to_blob(&engine_a, &blobs));
    save_res.unwrap();
    assert!(
        !engine_a.is_snapshot_dirty(),
        "stream save must clear dirty flag"
    );

    let blob_path = tmp
        .path()
        .join("cache")
        .join("index")
        .join("fallback-snapshot.bin");
    let file_bytes = fs::metadata(&blob_path).unwrap().len();

    // 4) Cold load #2 into a brand-new engine from the persisted production blob.
    let engine_b = FallbackIndexEngine::new(ExclusionConfig {
        exclude_hidden: true,
        ..ExclusionConfig::default()
    })
    .unwrap();
    let roots_b = vec![root.clone()];
    let (st_b, trace_load) = {
        let reader = blobs.open_read(&snap_ref()).unwrap().unwrap();
        measure_with_peaks(|| engine_b.load_snapshot_reader(reader, &roots_b).unwrap())
    };
    let loaded_file_count = match st_b {
        SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            ..
        } => {
            assert_eq!(dir_count, 100_000);
            assert_eq!(file_count, 900_000);
            file_count
        }
        other => panic!("cold load failed: {other:?}"),
    };
    let (file_after, dir_after, est_after) =
        engine_b.with_store(|s| (s.file_count(), s.dir_count(), s.estimated_bytes()));
    assert_eq!((file_after, dir_after), (file_pre_save, dir_pre_save));
    assert_eq!(
        est_after, est_pre_save,
        "estimated_bytes must match between saved and freshly loaded stores"
    );

    let (save_base, save_peak, save_end, save_ms) = (
        trace_save.base,
        trace_save.peak,
        trace_save.end,
        trace_save.elapsed,
    );
    let (load_base, load_peak, load_end, load_ms) = (
        trace_load.base,
        trace_load.peak,
        trace_load.end,
        trace_load.elapsed,
    );
    println!("=== M4 1,000,000-entry (900k files + 100k dirs) stream snapshot release metrics ===");
    println!("snapshot_version               = 4 (production persist_snapshot_stream)");
    println!(
        "disk_file_bytes                = {file_bytes} ({:.2} MiB)",
        file_bytes as f64 / MIB
    );
    println!("seed_put_streaming_ms          = {seed_put_ms:.2}");
    println!(
        "production_persist_save_ms     = {:.2}",
        save_ms.as_secs_f64() * 1000.0
    );
    println!(
        "cold_load_open_read_ms (seed)  = {:.2} -> count={file_before}, dirs={dir_before}",
        trace_seed.elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "cold_load_open_read_ms (final) = {:.2} -> count={loaded_file_count}",
        load_ms.as_secs_f64() * 1000.0
    );
    println!(
        "estimated_bytes before/after   = {est_pre_save} / {est_after} ({:.2} MiB)",
        est_after as f64 / MIB
    );
    println!(
        "save mem MiB (WS/Private)      = base {:.2}/{:.2} -> peak {:.2}/{:.2} -> end {:.2}/{:.2}",
        save_base.0 as f64 / MIB,
        save_base.1 as f64 / MIB,
        save_peak.0 as f64 / MIB,
        save_peak.1 as f64 / MIB,
        save_end.0 as f64 / MIB,
        save_end.1 as f64 / MIB,
    );
    println!(
        "load mem MiB (WS/Private)      = base {:.2}/{:.2} -> peak {:.2}/{:.2} -> end {:.2}/{:.2}",
        load_base.0 as f64 / MIB,
        load_base.1 as f64 / MIB,
        load_peak.0 as f64 / MIB,
        load_peak.1 as f64 / MIB,
        load_end.0 as f64 / MIB,
        load_end.1 as f64 / MIB,
    );
    println!(
        "seed load mem MiB (WS/Private) = base {:.2}/{:.2} -> peak {:.2}/{:.2} -> end {:.2}/{:.2}",
        trace_seed.base.0 as f64 / MIB,
        trace_seed.base.1 as f64 / MIB,
        trace_seed.peak.0 as f64 / MIB,
        trace_seed.peak.1 as f64 / MIB,
        trace_seed.end.0 as f64 / MIB,
        trace_seed.end.1 as f64 / MIB,
    );
    // Peak private-bytes growth during cold load must stay well below a 3x copy storm
    // (store steady-state footprint is est_after bytes).
    let load_private_growth = load_peak.1.saturating_sub(load_base.1);
    assert!(
        (load_private_growth as f64) < (est_after as f64) * 1.5,
        "cold load private bytes growth {load_private_growth} must be well below 3x store size {est_after}"
    );
    let save_private_growth = save_peak.1.saturating_sub(save_base.1);
    assert!(
        (save_private_growth as f64) < (est_pre_save as f64) * 1.5,
        "stream save private bytes growth {save_private_growth} must be well below 3x store size {est_pre_save}"
    );
}
