use super::*;

fn fixture() -> (TempDir, PathBuf, PathBuf, FallbackIndexEngine) {
    let tmp = TempDir::new().unwrap();
    let a = tmp.path().join("first");
    let b = tmp.path().join("second");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("known.txt"), b"known").unwrap();
    fs::write(b.join("added.txt"), b"added").unwrap();
    let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
    engine.start_full_scan(vec![a.clone()]);
    engine.wait_for_scan_test();
    (tmp, a, b, engine)
}

#[test]
fn incremental_add_keeps_visible_files() {
    let (_tmp, a, b, engine) = fixture();
    let gate = engine.gate_next_scan_test();
    let outcome = engine.apply_roots(vec![a.clone(), b.clone()]);
    assert_eq!(outcome.scheduled_regions, 1);
    assert_eq!(
        gate.entered.recv_timeout(Duration::from_secs(10)).unwrap(),
        vec![b]
    );
    assert_eq!(engine.stats().file_count, 1);
    assert!(contains(&engine, "known.txt"));
    gate.release.send(()).unwrap();
    engine.wait_for_scan_test();
    assert_eq!(engine.stats().file_count, 2);
    assert!(contains(&engine, "added.txt"));
}

#[test]
fn incremental_stale_batch_is_rejected() {
    let (_tmp, a, b, engine) = fixture();
    let gate = engine.gate_next_scan_test();
    engine.apply_roots(vec![a.clone(), b.clone()]);
    assert_eq!(
        gate.entered.recv_timeout(Duration::from_secs(10)).unwrap(),
        vec![b]
    );
    engine.apply_roots(vec![a]);
    gate.release.send(()).unwrap();
    engine.wait_for_scan_test();
    assert!(!contains(&engine, "added.txt"));
    assert!(contains(&engine, "known.txt"));
    assert_eq!(engine.stats().file_count, 1);
}

#[test]
fn incremental_exclusion_and_pause() {
    let (_tmp, a, b, engine) = fixture();
    engine.set_paused(true);
    let outcome = engine.apply_roots(vec![a.clone(), b]);
    assert!(outcome.pending);
    assert_eq!(outcome.scheduled_regions, 0);
    assert!(contains(&engine, "known.txt"));
    let mut config = ExclusionConfig::default();
    config.rules.push(rule(
        "exclude-a",
        ExclusionRuleKind::Directory,
        &a.to_string_lossy(),
        true,
    ));
    engine.apply_exclusion_config(config).unwrap();
    assert!(!contains(&engine, "known.txt"));
    engine
        .apply_exclusion_config(ExclusionConfig::default())
        .unwrap();
    assert!(!contains(&engine, "known.txt"));
    engine.set_paused(false);
    engine.wait_for_scan_test();
    assert!(contains(&engine, "known.txt"));
    assert!(contains(&engine, "added.txt"));
}

fn contains(engine: &FallbackIndexEngine, name: &str) -> bool {
    engine
        .search(
            name,
            FileCategory::Document,
            10,
            &HashMap::new(),
            engine.next_query_gen(),
        )
        .is_some_and(|(hits, _)| hits.iter().any(|hit| hit.title == name))
}
