use super::*;

#[track_caller]
fn wait_for_index(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "index condition was not met in 10s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sync_scan_prunes_node_modules() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    fs::write(root.join("src/keep.log"), b"log").unwrap();
    fs::write(
        root.join("node_modules/pkg/ignored.js"),
        b"module.exports = {}",
    )
    .unwrap();

    let base_cfg = ExclusionConfig {
        rules: preset_rule_packs(),
        ..cfg_default()
    };
    let matcher = ExclusionMatcher::compile(&base_cfg).unwrap();
    let mut store = IndexStore::new();
    sync_scan_into_store(&[root.to_path_buf()], &matcher, &mut store);

    // Assert exact paths on a freshly built store, independent of fuzzy parent matches.
    let actual: std::collections::HashSet<_> = (0..store.len())
        .map(|idx| PathBuf::from(store.materialize_entry(idx).path))
        .collect();
    let expected = [
        root.to_path_buf(),
        root.join("src"),
        root.join("src/main.rs"),
        root.join("src/keep.log"),
    ];
    assert_eq!(actual, expected.into_iter().collect());
}

#[test]
fn apply_exclusions_prunes_and_rescans_only_changed_directory() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("keep.log"), b"test").unwrap();
    let secret_dir = root.join("secret_dir");
    fs::create_dir_all(&secret_dir).unwrap();
    fs::write(secret_dir.join("revealed.txt"), b"ok").unwrap();
    let base_cfg = ExclusionConfig {
        rules: vec![rule(
            "secret",
            ExclusionRuleKind::Directory,
            &secret_dir.to_string_lossy(),
            true,
        )],
        ..Default::default()
    };
    let mru = HashMap::new();
    let engine = FallbackIndexEngine::new(base_cfg.clone()).unwrap();
    engine.start_full_scan(vec![root.to_path_buf()]);
    wait_for_index(|| {
        let stats = engine.stats();
        !stats.is_scanning && stats.file_count > 0
    });
    let gen1 = engine.next_query_gen();
    let (before, _) = engine
        .search("keep.log", FileCategory::All, 20, &mru, gen1)
        .unwrap();
    assert!(before.iter().any(|hit| hit.title == "keep.log"));

    let mut tighter = base_cfg;
    tighter
        .rules
        .push(rule("no_log", ExclusionRuleKind::Extension, "log", true));
    let diff = engine.apply_exclusion_config(tighter.clone()).unwrap();
    assert!(diff.has_additions);
    assert!(!diff.needs_full_rescan);
    assert_eq!(diff.newly_excluded_count, 1);

    let gen2 = engine.next_query_gen();
    let (after, _) = engine
        .search("keep.log", FileCategory::All, 20, &mru, gen2)
        .unwrap();
    assert!(!after.iter().any(|hit| hit.title == "keep.log"));

    // Removing a Directory rule triggers targeted rescan without full rebuild.
    let hits = engine
        .search(
            "revealed.txt",
            FileCategory::All,
            20,
            &mru,
            engine.next_query_gen(),
        )
        .unwrap()
        .0;
    assert!(!hits.iter().any(|hit| hit.title == "revealed.txt"));
    let mut removed_dir_cfg = tighter;
    removed_dir_cfg.rules.retain(|r| r.id != "secret");
    let rm_diff = engine.apply_exclusion_config(removed_dir_cfg).unwrap();
    assert!(!rm_diff.needs_full_rescan);
    assert_eq!(rm_diff.removed_dirs, vec![secret_dir]);
    wait_for_index(|| {
        engine
            .search(
                "revealed.txt",
                FileCategory::All,
                20,
                &mru,
                engine.next_query_gen(),
            )
            .is_some_and(|(hits, _)| hits.iter().any(|h| h.title == "revealed.txt"))
    });

    engine.stop();
}

#[test]
fn overlapping_roots_yield_no_duplicate_counts() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("top.txt"), b"top").unwrap();
    fs::write(sub.join("nested.txt"), b"nested").unwrap();

    let cfg = cfg_default();
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();

    let mut store1 = IndexStore::new();
    sync_scan_into_store(&[root.to_path_buf(), sub.clone()], &matcher, &mut store1);
    assert_eq!(store1.len(), 4); // root, sub, top.txt, nested.txt

    // Reversed root order and repeated sync into the same store produce identical count.
    let mut store2 = IndexStore::new();
    sync_scan_into_store(&[sub.clone(), root.to_path_buf()], &matcher, &mut store2);
    assert_eq!(store2.len(), 4);

    sync_scan_into_store(&[root.to_path_buf(), sub], &matcher, &mut store2);
    assert_eq!(store2.len(), 4);
}

#[test]
fn status_callback_fires_on_pause_apps_and_full_scan_completion() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("hello.txt"), b"hello").unwrap();

    let cfg = cfg_default();
    let engine = Arc::new(FallbackIndexEngine::new(cfg.clone()).unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let engine_cb = Arc::clone(&engine);
    engine.set_status_callback(Arc::new(move || {
        // Calling stats() inside callback confirms no store/watcher lock is held.
        let _ = engine_cb.stats();
        hits_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }));

    // set_paused fires only on actual state transitions.
    engine.set_paused(true);
    assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 1);
    engine.set_paused(true);
    assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 1);
    engine.set_paused(false);
    assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 2);

    // set_apps fires immediately.
    engine.set_apps(vec![make_entry(
        r"D:\Apps\demo.exe",
        "demo.exe",
        r"D:\Apps",
        "exe",
        false,
    )]);
    assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 3);

    // start_full_scan fires on start (0 -> 1) and completion (1 -> 0 / merged).
    engine.start_full_scan(vec![root.to_path_buf()]);
    wait_for_index(|| {
        let stats = engine.stats();
        !stats.is_scanning
            && stats.file_count > 0
            && hits.load(std::sync::atomic::Ordering::Acquire) >= 5
    });
    let stats = engine.stats();
    assert!(!stats.is_scanning);
    assert!(stats.file_count > 0);
    assert!(
        hits.load(std::sync::atomic::Ordering::Acquire) >= 5,
        "expected >= 5 callbacks (pause, resume, set_apps, scan start, scan complete), got {}",
        hits.load(std::sync::atomic::Ordering::Acquire)
    );

    // apply_exclusion_config pruning fires when entries are actually removed.
    let before_prune = hits.load(std::sync::atomic::Ordering::Acquire);
    let mut tighter = cfg;
    tighter
        .rules
        .push(rule("no_txt", ExclusionRuleKind::Extension, "txt", true));
    let diff = engine.apply_exclusion_config(tighter).unwrap();
    assert_eq!(diff.newly_excluded_count, 1);
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::Acquire),
        before_prune + 1
    );

    engine.stop();
}

#[test]
fn hybrid_engine_without_pipe_runs_fallback_mode_cleanly() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("notes.txt"), b"hello").unwrap();
    fs::write(root.join("scratch.log"), b"log").unwrap();

    let cfg = cfg_default();
    let engine = HybridIndexEngine::new(cfg.clone(), None).unwrap();
    assert_eq!(engine.stats().mode, IndexMode::FallbackDirIndex);
    assert!(engine.service_version().is_none());
    assert!(engine.volume_statuses().is_empty());

    engine.set_apps(vec![make_entry(
        r"D:\Apps\DemoApp.exe",
        "DemoApp.exe",
        r"D:\Apps",
        "exe",
        false,
    )]);
    engine.start_full_scan(vec![root.to_path_buf()]);
    wait_for_index(|| {
        let stats = engine.stats();
        !stats.is_scanning && stats.file_count >= 2
    });

    let mru = HashMap::new();
    let g1 = engine.next_query_gen();
    let (hits, _) = engine
        .search("DemoApp", FileCategory::App, 10, &mru, g1)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "DemoApp.exe");

    let mut tighter = cfg;
    tighter
        .rules
        .push(rule("no_log", ExclusionRuleKind::Extension, "log", true));
    let diff = engine.apply_exclusion_config(tighter).unwrap();
    assert!(diff.has_additions);
    assert_eq!(diff.newly_excluded_count, 1);

    let g2 = engine.next_query_gen();
    let (log_hits, _) = engine
        .search("scratch.log", FileCategory::All, 10, &mru, g2)
        .unwrap();
    assert!(log_hits.is_empty());

    engine.set_paused(true);
    assert!(engine.is_paused());
    assert_eq!(engine.stats().mode, IndexMode::Paused);
    engine.set_paused(false);
    assert!(!engine.is_paused());
    assert_eq!(engine.stats().mode, IndexMode::FallbackDirIndex);

    engine.stop();
}

#[test]
fn fallback_pause_and_resume_scans_deferred_roots_and_changes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let hidden_excl = root.join("excluded_dir");
    fs::create_dir_all(&hidden_excl).unwrap();
    fs::write(root.join("hello.txt"), b"hello").unwrap();
    fs::write(hidden_excl.join("unexcluded.txt"), b"later").unwrap();

    let cfg = ExclusionConfig {
        rules: vec![rule(
            "excl_dir",
            ExclusionRuleKind::Directory,
            &hidden_excl.to_string_lossy(),
            true,
        )],
        exclude_hidden: false,
        exclude_system: false,
        max_file_size_bytes: None,
    };
    let engine = FallbackIndexEngine::new(cfg.clone()).unwrap();
    let mru = HashMap::new();

    // (a) Defer initial scan while paused, then execute automatically on resume.
    engine.set_paused(true);
    engine.start_full_scan(vec![root.to_path_buf()]);
    let s_paused = engine.stats();
    assert_eq!(s_paused.mode, IndexMode::Paused);
    assert_eq!(s_paused.file_count, 0);
    assert!(!s_paused.is_scanning);

    engine.set_paused(false);
    wait_for_index(|| {
        let s = engine.stats();
        !s.is_scanning && s.file_count > 0
    });
    let g1 = engine.next_query_gen();
    assert_eq!(
        engine
            .search("hello.txt", FileCategory::All, 10, &mru, g1)
            .unwrap()
            .0
            .len(),
        1
    );

    // (b) Filesystem change while paused is held back until resume.
    engine.set_paused(true);
    fs::write(root.join("added_while_paused.txt"), b"new").unwrap();
    let g2 = engine.next_query_gen();
    assert!(
        engine
            .search("added_while_paused.txt", FileCategory::All, 10, &mru, g2)
            .unwrap()
            .0
            .is_empty(),
        "change made while paused must not be indexed before resume"
    );

    engine.set_paused(false);
    wait_for_index(|| {
        engine
            .search(
                "added_while_paused.txt",
                FileCategory::All,
                10,
                &mru,
                engine.next_query_gen(),
            )
            .is_some_and(|(hits, _)| hits.iter().any(|h| h.title == "added_while_paused.txt"))
    });

    // (c) Relaxing an excluded directory rule while paused rescans on resume.
    engine.set_paused(true);
    let relaxed_cfg = cfg_default();
    engine.apply_exclusion_config(relaxed_cfg).unwrap();
    let g3 = engine.next_query_gen();
    assert!(
        engine
            .search("unexcluded.txt", FileCategory::All, 10, &mru, g3)
            .unwrap()
            .0
            .is_empty()
    );

    engine.set_paused(false);
    wait_for_index(|| {
        engine
            .search(
                "unexcluded.txt",
                FileCategory::All,
                10,
                &mru,
                engine.next_query_gen(),
            )
            .is_some_and(|(hits, _)| hits.iter().any(|h| h.title == "unexcluded.txt"))
    });

    engine.stop();
}

#[test]
fn hybrid_disconnect_while_paused_then_resume_triggers_fallback_scan() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("after_resume.txt"), b"ok").unwrap();

    let cfg = cfg_default();
    let engine = HybridIndexEngine::new(cfg, None).unwrap();
    engine.simulate_connected_paused_for_test(vec![root.to_path_buf()]);

    assert!(engine.trigger_disconnect_for_test());
    let after_disc = engine.stats();
    assert_eq!(after_disc.mode, IndexMode::Paused);
    assert_eq!(after_disc.file_count, 0);
    assert!(!after_disc.is_scanning);

    engine.set_paused(false);
    let mru = HashMap::new();
    wait_for_index(|| {
        let stats = engine.stats();
        stats.mode == IndexMode::FallbackDirIndex
            && stats.file_count > 0
            && engine
                .search(
                    "after_resume.txt",
                    FileCategory::All,
                    10,
                    &mru,
                    engine.next_query_gen(),
                )
                .is_some_and(|(hits, _)| hits.iter().any(|h| h.title == "after_resume.txt"))
    });
    engine.stop();
}

#[test]
fn explicit_root_below_dev_preset_survives_pruning() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("node_modules/tool");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("src/lib.rs"), b"test").unwrap();
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
    let mut store = IndexStore::new();
    sync_scan_into_store(&[root], &matcher, &mut store);
    assert_eq!(store.len(), 3);
    assert_eq!(store.prune(&matcher), 0);
}

#[test]
fn watcher_reconciles_renames_across_exclusion_inside_explicit_root() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("node_modules/tool");
    let excluded = root.join("scratch");
    fs::create_dir_all(&excluded).unwrap();
    let config = ExclusionConfig {
        rules: preset_rule_packs()
            .into_iter()
            .chain([rule(
                "scratch",
                ExclusionRuleKind::Directory,
                &excluded.to_string_lossy(),
                true,
            )])
            .collect(),
        ..cfg_default()
    };
    let engine = FallbackIndexEngine::new(config).unwrap();
    let visible_file = root.join("move_probe.txt");
    let excluded_file = excluded.join("move_probe.txt");
    fs::write(&excluded_file, b"probe").unwrap();
    engine.apply_roots(vec![root.clone()]);
    wait_for_index(|| !engine.stats().is_scanning);
    assert_eq!(engine.stats().file_count, 0);

    fs::rename(&excluded_file, &visible_file).unwrap();
    wait_for_index(|| engine.stats().file_count == 1);
    let (hits, _) = engine
        .search(
            "move_probe",
            FileCategory::Document,
            10,
            &HashMap::new(),
            engine.next_query_gen(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        PathBuf::from(&hits[0].file_entry.as_ref().unwrap().path),
        visible_file
    );

    fs::rename(&visible_file, &excluded_file).unwrap();
    let transient = root.join("transient.txt");
    fs::write(&transient, b"temporary").unwrap();
    fs::remove_file(&transient).unwrap();
    wait_for_index(|| engine.stats().file_count == 0);
    engine.stop();
}

#[test]
fn stop_and_clear_files_preserves_apps() {
    let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
    engine.set_apps(vec![make_entry(
        r"D:\Apps\KeepMe.exe",
        "KeepMe.exe",
        r"D:\Apps",
        "exe",
        false,
    )]);
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("drop_me.txt"), b"x").unwrap();
    engine.start_full_scan(vec![tmp.path().to_path_buf()]);
    wait_for_index(|| {
        let s = engine.stats();
        !s.is_scanning && s.file_count > 0
    });
    assert!(engine.stats().file_count > 0);
    engine.stop_and_clear_files();
    let cleared = engine.stats();
    assert_eq!(cleared.file_count, 0);
    assert_eq!(cleared.dir_count, 0);
    assert_eq!(cleared.last_updated_ts, 0);
    let g = engine.next_query_gen();
    let (app_hits, _) = engine
        .search("KeepMe", FileCategory::App, 10, &HashMap::new(), g)
        .unwrap();
    assert_eq!(app_hits.len(), 1);
}
