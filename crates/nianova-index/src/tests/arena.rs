use super::*;

#[test]
fn created_time_is_not_scan_time() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("old.txt");
    let row = make_entry(
        &path.to_string_lossy(),
        "old.txt",
        &tmp.path().to_string_lossy(),
        "txt",
        false,
    );
    let mut store = IndexStore::new();
    store.upsert_entry(&row);
    assert_eq!(store.created_ts(0), None);
    store.upsert_entry_with_created(&row, Some(1_700_000_000));
    store.upsert_entry(&row);
    assert_eq!(store.created_ts(0), Some(1_700_000_000));
    let snapshot = store.export_snapshot().unwrap();
    let mut restored = IndexStore::new();
    restored.load_snapshot(snapshot).unwrap();
    assert_eq!(restored.created_ts(0), Some(1_700_000_000));
    restored.remove_path(&path);
    restored.upsert_entry(&row);
    assert_eq!(restored.created_ts(0), None);
}

#[test]
fn incremental_file_count_excludes_directories() {
    let root = std::env::temp_dir().join("count");
    let kept = root.join("keep");
    let gone = root.join("gone");
    let mut store = IndexStore::new();
    for dir in [&kept, &gone] {
        let file = dir.join("note.txt");
        store.upsert_entry(&make_entry(
            &file.to_string_lossy(),
            "note.txt",
            &dir.to_string_lossy(),
            "txt",
            false,
        ));
        store.upsert_entry(&make_entry(
            &dir.to_string_lossy(),
            &dir.file_name().unwrap().to_string_lossy(),
            &root.to_string_lossy(),
            "",
            true,
        ));
    }
    assert_eq!(store.file_count(), 2);
    store.retain_roots(std::slice::from_ref(&kept));
    assert_eq!(store.file_count(), 1);
    assert!(!store.files().iter().filter(|f| f.is_alive()).any(|f| {
        store
            .materialize_path(f.parent, store.pool_str(f.name_off, f.name_len))
            .contains("gone")
    }));
    store.remove_path(&kept);
    assert_eq!(store.file_count(), 0);
}

#[test]
fn arena_materializes_nested_paths_upserts_removes_and_prunes() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"C:\", false, false);
    let docs = store.insert_dir(root, "Documents", false, false);
    let q4 = store.insert_dir(docs, "2026Q4", false, false);
    store.insert_file(
        q4,
        "季度报告_2026Q4.docx",
        "docx",
        FileCategory::Document,
        2048,
        1_700_000_000,
        false,
        false,
    );
    let sep = std::path::MAIN_SEPARATOR;
    let expected_path = format!(r"C:\Documents{sep}2026Q4{sep}季度报告_2026Q4.docx");
    let materialized = store.materialize_entry(0);
    assert_eq!(materialized.path, expected_path);
    assert_eq!(materialized.parent_dir, format!(r"C:\Documents{sep}2026Q4"));
    assert_eq!(store.dir_count(), 3);
    assert_eq!(store.len(), 1);

    // Upsert updates existing entry in place without duplicating.
    let mut updated = materialized.clone();
    updated.size_bytes = 4096;
    store.upsert_entry(&updated);
    assert_eq!(store.len(), 1);
    assert_eq!(store.materialize_entry(0).size_bytes, 4096);

    // Add another entry and prune by extension.
    store.insert_file(
        q4,
        "scratch.tmp",
        "tmp",
        FileCategory::Other,
        10,
        1_700_000_001,
        false,
        false,
    );
    assert_eq!(store.len(), 2);

    let matcher = ExclusionMatcher::compile(&ExclusionConfig {
        rules: vec![rule("e1", ExclusionRuleKind::Extension, "tmp", true)],
        exclude_hidden: false,
        exclude_system: false,
        max_file_size_bytes: None,
    })
    .unwrap();
    let pruned = store.prune(&matcher);
    assert_eq!(pruned, 1);
    assert_eq!(store.len(), 1);

    // Remove directory subtree marks child file dead.
    store.remove_path(Path::new(&format!(r"C:\Documents{sep}2026Q4")));
    assert_eq!(store.len(), 0);
    assert_eq!(store.dir_count(), 2);
}

#[test]
fn arena_revives_dead_ancestors_in_ensure_dir_chain() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"C:\", false, false);
    let parent = store.insert_dir(root, "Parent", false, false);
    let child = store.insert_dir(parent, "Child", false, false);
    store.insert_file(
        child,
        "old.txt",
        "txt",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );
    assert_eq!(store.dir_count(), 3);
    assert_eq!(store.len(), 1);

    let sep = std::path::MAIN_SEPARATOR;
    let parent_path = r"C:\Parent";
    let child_path = format!(r"C:\Parent{sep}Child");
    store.remove_path(Path::new(parent_path));
    assert_eq!(store.dir_count(), 1);
    assert_eq!(store.len(), 0);

    let revived_entry = make_entry(
        &format!(r"C:\Parent{sep}Child{sep}new.txt"),
        "new.txt",
        &child_path,
        "txt",
        false,
    );
    store.upsert_entry(&revived_entry);
    assert_eq!(store.dir_count(), 3);
    assert_eq!(store.len(), 1);
    assert!(store.dirs()[parent as usize].alive);
    assert!(store.dirs()[child as usize].alive);

    // Removing parent again cleans up revived subtree without underflow.
    store.remove_path(Path::new(parent_path));
    assert_eq!(store.dir_count(), 1);
    assert_eq!(store.len(), 0);
}

#[test]
fn arena_drive_root_materializes_and_ensures_dir_chain_cleanly() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\", true, true);
    let sep = std::path::MAIN_SEPARATOR;

    assert_eq!(store.materialize_dir(root), r"D:\");
    assert_eq!(store.materialize_path(root, "a.txt"), r"D:\a.txt");
    assert!(!store.materialize_path(root, "a.txt").contains(r"\\"));
    assert_ne!(store.materialize_dir(root), "D:");

    let work = store.insert_dir(root, "Work", false, false);
    assert_eq!(store.materialize_dir(work), r"D:\Work");
    assert_eq!(
        store.materialize_path(work, "b.txt"),
        format!(r"D:\Work{sep}b.txt")
    );

    #[cfg(windows)]
    {
        let mut chain_store = IndexStore::new();
        let root_id = chain_store.ensure_dir_chain(Path::new(r"D:\"));
        assert_eq!(chain_store.materialize_dir(root_id), r"D:\");
        assert_eq!(chain_store.materialize_path(root_id, "a.txt"), r"D:\a.txt");

        let work_id = chain_store.ensure_dir_chain(Path::new(r"D:\Work"));
        assert_eq!(chain_store.materialize_dir(work_id), r"D:\Work");
        assert_eq!(
            chain_store.materialize_path(work_id, "b.txt"),
            r"D:\Work\b.txt"
        );
        assert!(
            !chain_store
                .materialize_path(work_id, "b.txt")
                .contains(r"\\")
        );
        assert_ne!(chain_store.materialize_dir(root_id), "D:");

        // Upserting a root-level file with empty parent_dir keeps D:\ intact.
        let root_file = make_entry(r"D:\a.txt", "a.txt", "", "txt", false);
        chain_store.upsert_entry(&root_file);
        assert_eq!(chain_store.materialize_entry(0).parent_dir, r"D:\");
        assert_eq!(chain_store.materialize_entry(0).path, r"D:\a.txt");
    }
}

#[cfg(windows)]
#[test]
fn case_only_rename_refreshes_directory_and_file_spelling() {
    let mut store = IndexStore::new();
    for (dir, name) in [("Old", "file.txt"), ("OLD", "File.TXT")] {
        let path = format!(r"D:\{dir}");
        store.upsert_entry(&make_entry(&path, dir, r"D:\", "", true));
        store.upsert_entry(&make_entry(
            &format!(r"{path}\{name}"),
            name,
            &path,
            "txt",
            false,
        ));
    }
    assert_eq!(store.len(), 2);
    assert_eq!(store.materialize_entry(1).path, r"D:\OLD\File.TXT");
}
