use nianova_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};
fn entry(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> UsnVolumeEntry {
    UsnVolumeEntry {
        frn,
        parent_frn,
        name: name.into(),
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}
use super::*;

#[test]
fn usn_store_resolves_chains_filters_roots_guards_cycles_and_applies_events() {
    let root_frn_with_seq = 0x0005_0000_0000_0005u64;
    let snapshot = UsnSnapshot {
        volume_root: r"D:\".into(),
        cursor: UsnJournalCursor {
            journal_id: 1,
            next_usn: 100,
        },
        entries: vec![
            // Explicit root dir (hidden + system to confirm should_exclude_root_dir applies).
            UsnVolumeEntry {
                frn: 10,
                parent_frn: root_frn_with_seq,
                name: "Work".into(),
                is_dir: true,
                is_hidden: true,
                is_system: true,
            },
            // Sibling sharing prefix must be excluded (D:\Work2 vs D:\Work).
            entry(11, root_frn_with_seq, "Work2", true),
            entry(12, 11, "sibling.txt", false),
            // Allowed nested directory and file.
            entry(20, 10, "docs", true),
            entry(21, 20, "notes.md", false),
            // Excluded by glob pattern (node_modules) including child.
            entry(30, 10, "node_modules", true),
            entry(31, 30, "index.js", false),
            // Excluded by hidden flag on non-root directory (and its file child).
            UsnVolumeEntry {
                frn: 40,
                parent_frn: 10,
                name: "hidden_sub".into(),
                is_dir: true,
                is_hidden: true,
                is_system: false,
            },
            entry(41, 40, "secret.txt", false),
            // Cycle: 50 -> 51 -> 50 (must terminate safely and be skipped).
            entry(50, 51, "loop_a", true),
            entry(51, 50, "loop_b", true),
        ],
    };

    let cfg = ExclusionConfig {
        rules: vec![rule(
            "g1",
            ExclusionRuleKind::GlobPattern,
            "node_modules",
            true,
        )],
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: None,
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    let roots = vec![PathBuf::from(r"D:\Work")];
    let mut store = IndexStore::new();
    let mut usn = UsnVolumeIndex::from_snapshot(snapshot, &roots, &matcher, &mut store);
    assert_eq!(usn.volume_root(), r"D:\");
    assert_eq!(usn.roots(), roots.as_slice());

    let search = SearchEngine::new();
    let cancel = AtomicU64::new(1);
    let mru = HashMap::new();
    let titles_for = |store: &IndexStore, q: &str| -> Vec<String> {
        search
            .search(store, q, FileCategory::All, 20, &mru, &cancel, 1)
            .unwrap()
            .0
            .into_iter()
            .map(|i| i.title)
            .collect()
    };

    // Explicit root Work (hidden+system), docs, and notes.md are kept.
    assert_eq!(store.len(), 3);
    assert!(titles_for(&store, "Work").contains(&"Work".to_owned()));
    assert!(titles_for(&store, "notes.md").contains(&"notes.md".to_owned()));
    assert!(titles_for(&store, "sibling.txt").is_empty());
    assert!(titles_for(&store, "index.js").is_empty());
    assert!(titles_for(&store, "secret.txt").is_empty());
    assert!(titles_for(&store, "loop_a").is_empty());

    // Create inside allowed root succeeds; Create outside root is ignored.
    assert!(usn.apply_events(
        &[
            UsnRecordEvent::Create(entry(60, 20, "created.rs", false)),
            UsnRecordEvent::Create(entry(61, 11, "outside.rs", false)),
        ],
        &matcher,
        &mut store,
    ));
    assert_eq!(titles_for(&store, "created.rs"), vec!["created.rs"]);
    assert!(titles_for(&store, "outside.rs").is_empty());

    // Rename file within root removes old path and adds new path.
    assert!(usn.apply_events(
        &[UsnRecordEvent::Rename {
            frn: 60,
            parent_frn: 20,
            name: "renamed.rs".into(),
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }],
        &matcher,
        &mut store,
    ));
    assert!(titles_for(&store, "created.rs").is_empty());
    assert_eq!(titles_for(&store, "renamed.rs"), vec!["renamed.rs"]);

    // BasicInfoChange marking a file hidden removes it when exclude_hidden is true.
    assert!(usn.apply_events(
        &[UsnRecordEvent::BasicInfoChange(UsnVolumeEntry {
            frn: 60,
            parent_frn: 20,
            name: "renamed.rs".into(),
            is_dir: false,
            is_hidden: true,
            is_system: false,
        })],
        &matcher,
        &mut store,
    ));
    assert!(titles_for(&store, "renamed.rs").is_empty());

    // Delete removes existing entry cleanly; renaming a directory updates descendant paths.
    assert!(usn.apply_events(
        &[UsnRecordEvent::Rename {
            frn: 20,
            parent_frn: 10,
            name: "documents".into(),
            is_dir: true,
            is_hidden: false,
            is_system: false,
        }],
        &matcher,
        &mut store,
    ));
    let (notes_hits, _) = search
        .search(&store, "notes.md", FileCategory::All, 10, &mru, &cancel, 1)
        .unwrap();
    assert_eq!(notes_hits.len(), 1);
    assert!(notes_hits[0].subtitle.ends_with(r"Work\documents"));

    assert!(usn.apply_events(&[UsnRecordEvent::Delete { frn: 21 }], &matcher, &mut store,));
    assert!(titles_for(&store, "notes.md").is_empty());
}

#[test]
fn usn_explicit_non_drive_root_survives_prune_and_dir_delete_cleans_children() {
    let root_frn = 0x0001_0000_0000_0005u64;
    let snapshot = UsnSnapshot {
        volume_root: r"D:\".into(),
        cursor: UsnJournalCursor {
            journal_id: 7,
            next_usn: 50,
        },
        entries: vec![
            // Hidden + system explicit non-drive root D:\Work.
            UsnVolumeEntry {
                frn: 100,
                parent_frn: root_frn,
                name: "Work".into(),
                is_dir: true,
                is_hidden: true,
                is_system: true,
            },
            // Hidden non-root sibling dir under D:\Work (must be pruned).
            UsnVolumeEntry {
                frn: 101,
                parent_frn: 100,
                name: "hidden_dir".into(),
                is_dir: true,
                is_hidden: true,
                is_system: false,
            },
            // Normal subdirectory with nested grandchild and files.
            entry(110, 100, "project", true),
            entry(111, 110, "nested", true),
            entry(112, 111, "deep.rs", false),
            entry(113, 110, "top.txt", false),
        ],
    };

    let cfg = ExclusionConfig {
        rules: Vec::new(),
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: None,
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    let roots = vec![PathBuf::from(r"D:\Work")];
    let mut store = IndexStore::new();
    let mut usn = UsnVolumeIndex::from_snapshot(snapshot, &roots, &matcher, &mut store);

    // Work, project, nested, deep.rs, top.txt.
    assert_eq!(store.len(), 5);
    assert_eq!(
        store.prune(&matcher),
        0,
        "explicit non-drive root D:\\Work must survive prune"
    );
    assert_eq!(store.len(), 5);

    let search = SearchEngine::new();
    let cancel = AtomicU64::new(1);
    let mru = HashMap::new();
    let (work_hits, _) = search
        .search(&store, "Work", FileCategory::Folder, 10, &mru, &cancel, 1)
        .unwrap();
    assert!(work_hits.iter().any(|h| h.title == "Work"));

    // Deleting directory 110 cleans up 110, 111, 112, and 113 from both store and nodes.
    assert!(usn.apply_events(&[UsnRecordEvent::Delete { frn: 110 }], &matcher, &mut store));
    assert!(!usn.contains_frn(110));
    assert!(!usn.contains_frn(111));
    assert!(!usn.contains_frn(112));
    assert!(!usn.contains_frn(113));
    assert!(usn.contains_frn(100));
    assert_eq!(store.len(), 1);
    assert!(
        search
            .search(&store, "deep.rs", FileCategory::All, 10, &mru, &cancel, 1)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn usn_bfs_skips_excluded_subtrees_and_does_not_retain_them() {
    let root_frn = 0x0002_0000_0000_0005u64;
    let mut entries = vec![
        // Explicit hidden+system non-drive root D:\Work (must be kept).
        UsnVolumeEntry {
            frn: 10,
            parent_frn: root_frn,
            name: "Work".into(),
            is_dir: true,
            is_hidden: true,
            is_system: true,
        },
        // Non-excluded dir and file under D:\Work (must be kept).
        entry(20, 10, "src", true),
        entry(21, 20, "main.rs", false),
        // Excluded node_modules directory with 10 files (must NOT be retained).
        entry(30, 10, "node_modules", true),
    ];
    for i in 0..10u64 {
        entries.push(UsnVolumeEntry {
            frn: 31 + i,
            parent_frn: 30,
            name: format!("mod_{i}.js"),
            is_dir: false,
            is_hidden: false,
            is_system: false,
        });
    }

    let snapshot = UsnSnapshot {
        volume_root: r"D:\".into(),
        cursor: UsnJournalCursor {
            journal_id: 9,
            next_usn: 200,
        },
        entries,
    };
    let cfg = ExclusionConfig {
        rules: vec![rule(
            "g_nm",
            ExclusionRuleKind::GlobPattern,
            "node_modules",
            true,
        )],
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: None,
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    let roots = vec![PathBuf::from(r"D:\Work")];
    let mut store = IndexStore::new();
    let mut usn = UsnVolumeIndex::from_snapshot(snapshot, &roots, &matcher, &mut store);

    assert!(usn.contains_frn(10));
    assert!(usn.contains_frn(20));
    assert!(usn.contains_frn(21));
    assert!(!usn.contains_frn(30), "excluded dir must not be retained");
    for i in 0..10u64 {
        assert!(
            !usn.contains_frn(31 + i),
            "excluded child FRN {} must not be retained",
            31 + i
        );
    }
    assert_eq!(store.len(), 3); // Work, src, main.rs

    // Create inside unretained excluded dir is ignored cleanly in O(1).
    assert!(!usn.apply_events(
        &[UsnRecordEvent::Create(entry(99, 30, "late.js", false))],
        &matcher,
        &mut store,
    ));
    assert!(!usn.contains_frn(99));
    assert_eq!(store.len(), 3);
}

#[test]
fn usn_explicit_root_below_dev_preset_accepts_nested_changes_and_pruning() {
    let snapshot = UsnSnapshot {
        volume_root: r"D:\".into(),
        cursor: UsnJournalCursor {
            journal_id: 7,
            next_usn: 50,
        },
        entries: vec![
            entry(10, 5, "node_modules", true),
            entry(11, 10, "tool", true),
            entry(12, 11, "src", true),
            entry(13, 12, "lib.rs", false),
            entry(14, 11, ".git", true),
        ],
    };
    let roots = [PathBuf::from(r"D:\node_modules\tool")];
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
    let mut store = IndexStore::new();
    let mut usn = UsnVolumeIndex::from_snapshot(snapshot, &roots, &matcher, &mut store);
    assert_eq!(store.len(), 3);
    assert!(usn.apply_events(
        &[UsnRecordEvent::Create(entry(15, 12, "main.rs", false))],
        &matcher,
        &mut store
    ));
    assert_eq!(store.prune(&matcher), 0);
    assert_eq!(store.len(), 4);
}

#[test]
fn created_time_survives_usn_file_rename() {
    let root = PathBuf::from(r"C:\work");
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
    let mut store = IndexStore::new();
    let mut index = UsnVolumeIndex::from_snapshot(
        UsnSnapshot {
            volume_root: r"C:\".into(),
            cursor: UsnJournalCursor {
                journal_id: 1,
                next_usn: 1,
            },
            entries: vec![entry(10, 5, "work", true)],
        },
        &[root],
        &matcher,
        &mut store,
    );
    assert!(index.apply_events(
        &[UsnRecordEvent::CreatedAt(
            entry(11, 10, "old.txt", false),
            1_700_000_000
        )],
        &matcher,
        &mut store
    ));
    assert!(index.apply_events(
        &[UsnRecordEvent::Rename {
            frn: 11,
            parent_frn: 10,
            name: "renamed.txt".into(),
            is_dir: false,
            is_hidden: false,
            is_system: false
        }],
        &matcher,
        &mut store
    ));
    let idx = store
        .files()
        .iter()
        .position(|file| {
            file.alive && store.pool_str(file.name_off, file.name_len) == "renamed.txt"
        })
        .unwrap();
    assert_eq!(store.created_ts(idx), Some(1_700_000_000));
}
