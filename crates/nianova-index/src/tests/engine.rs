use super::*;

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
