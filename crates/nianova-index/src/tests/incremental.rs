use super::*;

#[test]
fn paused_root_addition_keeps_loaded_files_until_rules_exclude_them() {
    let root = PathBuf::from(r"D:\First");
    let added = PathBuf::from(r"D:\Second");
    let mut config = cfg_default();
    let mut store = IndexStore::new();
    let dir = store.insert_dir(NO_PARENT, r"D:\First", false, false);
    insert_files(
        &mut store,
        dir,
        &[("known.txt", "txt", FileCategory::Document, 5, 1)],
    );
    let roots = std::slice::from_ref(&root);
    let mut bytes = Vec::new();
    assert!(
        crate::snapshot::write_snapshot_stream(
            &mut bytes,
            &store,
            1,
            roots,
            crate::snapshot::exclusion_config_hash(&config),
            &[],
        )
        .unwrap()
    );
    let engine = FallbackIndexEngine::new(config.clone()).unwrap();
    engine.set_paused(true);
    assert!(matches!(
        engine.load_snapshot_bytes(&bytes, roots).unwrap(),
        crate::snapshot::SnapshotLoadStatus::Loaded { .. }
    ));
    let outcome = engine.apply_roots(vec![root.clone(), added]);
    assert!(outcome.pending);
    assert_eq!(outcome.scheduled_regions, 0);
    assert!(contains(&engine, "known.txt"));
    config.rules.push(rule(
        "exclude-first",
        ExclusionRuleKind::Directory,
        &root.to_string_lossy(),
        true,
    ));
    engine.apply_exclusion_config(config).unwrap();
    assert!(!contains(&engine, "known.txt"));
    engine.apply_exclusion_config(cfg_default()).unwrap();
    assert!(!contains(&engine, "known.txt"));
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
