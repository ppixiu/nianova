use super::*;

fn entry(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> UsnVolumeEntry {
    usn_entry(frn, parent_frn, name, is_dir, false)
}

fn usn_flags_entry(
    frn: u64,
    parent_frn: u64,
    name: &str,
    is_dir: bool,
    hidden: bool,
    system: bool,
) -> UsnVolumeEntry {
    UsnVolumeEntry {
        is_system: system,
        ..usn_entry(frn, parent_frn, name, is_dir, hidden)
    }
}

#[test]
fn usn_batch_prefilter_distinguishes_excluded_noise_and_tracked_references() {
    let root_frn = 0x0005_0000_0000_0005;
    let snapshot = usn_snapshot(
        r"D:\",
        1,
        100,
        vec![
            entry(10, root_frn, "Work", true),
            entry(20, 10, "docs", true),
            entry(21, 20, "notes.md", false),
            entry(30, 10, "node_modules", true),
            entry(31, 30, "index.js", false),
        ],
    );
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
    let mut store = IndexStore::new();
    let index =
        UsnVolumeIndex::from_snapshot(snapshot, &[PathBuf::from(r"D:\Work")], &matcher, &mut store);
    assert!(index.contains_frn(20));
    assert!(index.contains_frn(21));
    assert!(!index.contains_frn(30));
    assert!(!index.contains_frn(31));
    assert!(!index.batch_might_touch_tracked(&[
        UsnRecordEvent::Create(entry(32, 30, "new.js", false)),
        UsnRecordEvent::BasicInfoChange(entry(31, 30, "index.js", false)),
        usn_rename(31, 30, "renamed.js", false),
        UsnRecordEvent::Delete { frn: 31 },
    ]));
    for event in [
        UsnRecordEvent::Create(entry(32, 20, "new.md", false)),
        UsnRecordEvent::CreatedAt(entry(33, 20, "newer.md", false), 123),
        UsnRecordEvent::BasicInfoChange(entry(21, 20, "notes.md", false)),
        usn_rename(21, 30, "moved.md", false),
        UsnRecordEvent::Delete { frn: 21 },
        UsnRecordEvent::BasicInfoChange(entry(root_frn, root_frn, "", true)),
        UsnRecordEvent::Create(entry(40, root_frn, "Other", true)),
    ] {
        assert!(
            index.batch_might_touch_tracked(&[event]),
            "tracked reference"
        );
    }
}

#[test]
fn usn_store_resolves_chains_filters_roots_guards_cycles_and_applies_events() {
    let root_frn = 0x0005_0000_0000_0005u64;
    let snapshot = usn_snapshot(
        r"D:\",
        1,
        100,
        vec![
            // Explicit root dir (hidden + system to confirm should_exclude_root_dir applies).
            usn_flags_entry(10, root_frn, "Work", true, true, true),
            // Sibling sharing prefix must be excluded (D:\Work2 vs D:\Work).
            entry(11, root_frn, "Work2", true),
            entry(12, 11, "sibling.txt", false),
            // Allowed nested directory and file.
            entry(20, 10, "docs", true),
            entry(21, 20, "notes.md", false),
            // Excluded by glob pattern (node_modules) including child.
            entry(30, 10, "node_modules", true),
            entry(31, 30, "index.js", false),
            // Excluded by hidden flag on non-root directory (and its file child).
            usn_flags_entry(40, 10, "hidden_sub", true, true, false),
            entry(41, 40, "secret.txt", false),
            // Cycle: 50 -> 51 -> 50 (must terminate safely and be skipped).
            entry(50, 51, "loop_a", true),
            entry(51, 50, "loop_b", true),
        ],
    );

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
    fn titles_of(store: &IndexStore, q: &str) -> Vec<String> {
        search_titles(&SearchEngine::new(), store, q, FileCategory::All, 20)
    }

    // Explicit root Work (hidden+system), docs, and notes.md are kept.
    assert_eq!(store.len(), 3);
    for (q, expected) in [("Work", "Work"), ("notes.md", "notes.md")] {
        assert!(
            titles_of(&store, q).iter().any(|t| t == expected),
            "{q} -> {expected}"
        );
    }
    for absent in ["sibling.txt", "index.js", "secret.txt", "loop_a"] {
        assert!(
            titles_of(&store, absent).is_empty(),
            "{absent} must be excluded"
        );
    }

    // Create inside allowed root succeeds; Create outside root is ignored.
    assert!(usn.apply_events(
        &[
            UsnRecordEvent::Create(entry(60, 20, "created.rs", false)),
            UsnRecordEvent::Create(entry(61, 11, "outside.rs", false)),
        ],
        &matcher,
        &mut store,
    ));
    assert_eq!(titles_of(&store, "created.rs"), ["created.rs"]);
    assert!(titles_of(&store, "outside.rs").is_empty());

    // Rename file within root removes old path and adds new path.
    assert!(usn.apply_events(
        &[usn_rename(60, 20, "renamed.rs", false)],
        &matcher,
        &mut store,
    ));
    assert!(titles_of(&store, "created.rs").is_empty());
    assert_eq!(titles_of(&store, "renamed.rs"), ["renamed.rs"]);

    // BasicInfoChange marking a file hidden removes it when exclude_hidden is true.
    assert!(usn.apply_events(
        &[UsnRecordEvent::BasicInfoChange(usn_entry(
            60,
            20,
            "renamed.rs",
            false,
            true
        ))],
        &matcher,
        &mut store,
    ));
    assert!(titles_of(&store, "renamed.rs").is_empty());

    // Delete removes existing entry cleanly; renaming a directory updates descendant paths.
    assert!(usn.apply_events(
        &[usn_rename(20, 10, "documents", true)],
        &matcher,
        &mut store,
    ));
    let (notes_hits, _) = search
        .search(
            &store,
            "notes.md",
            FileCategory::All,
            10,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap();
    assert_eq!(notes_hits.len(), 1);
    assert!(notes_hits[0].subtitle.ends_with(r"Work\documents"));

    assert!(usn.apply_events(&[UsnRecordEvent::Delete { frn: 21 }], &matcher, &mut store));
    assert!(titles_of(&store, "notes.md").is_empty());
}

#[test]
fn usn_explicit_non_drive_root_survives_prune_and_dir_delete_cleans_children() {
    let root_frn = 0x0001_0000_0000_0005u64;
    let snapshot = usn_snapshot(
        r"D:\",
        7,
        50,
        vec![
            // Hidden + system explicit non-drive root D:\Work.
            usn_flags_entry(100, root_frn, "Work", true, true, true),
            // Hidden non-root sibling dir under D:\Work (must be pruned).
            usn_flags_entry(101, 100, "hidden_dir", true, true, false),
            // Normal subdirectory with nested grandchild and files.
            entry(110, 100, "project", true),
            entry(111, 110, "nested", true),
            entry(112, 111, "deep.rs", false),
            entry(113, 110, "top.txt", false),
        ],
    );

    let cfg = ExclusionConfig {
        exclude_hidden: true,
        exclude_system: true,
        ..cfg_default()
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
    let work_hits = search_titles(
        &SearchEngine::new(),
        &store,
        "Work",
        FileCategory::Folder,
        10,
    );
    assert!(work_hits.iter().any(|t| t == "Work"));

    // Deleting directory 110 cleans up 110, 111, 112, and 113 from both store and nodes.
    assert!(usn.apply_events(&[UsnRecordEvent::Delete { frn: 110 }], &matcher, &mut store));
    for frn in [110, 111, 112, 113] {
        assert!(!usn.contains_frn(frn), "frn {frn} must be removed");
    }
    assert!(usn.contains_frn(100));
    assert_eq!(store.len(), 1);
    assert!(
        search_titles(
            &SearchEngine::new(),
            &store,
            "deep.rs",
            FileCategory::All,
            10
        )
        .is_empty()
    );
}

#[test]
fn usn_bfs_skips_excluded_subtrees_and_does_not_retain_them() {
    let root_frn = 0x0002_0000_0000_0005u64;
    let mut entries = vec![
        // Explicit hidden+system non-drive root D:\Work (must be kept).
        usn_flags_entry(10, root_frn, "Work", true, true, true),
        // Non-excluded dir and file under D:\Work (must be kept).
        entry(20, 10, "src", true),
        entry(21, 20, "main.rs", false),
        // Excluded node_modules directory with 10 files (must NOT be retained).
        entry(30, 10, "node_modules", true),
    ];
    for i in 0..10u64 {
        entries.push(entry(31 + i, 30, &format!("mod_{i}.js"), false));
    }

    let snapshot = usn_snapshot(r"D:\", 9, 200, entries);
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
    let snapshot = usn_snapshot(
        r"D:\",
        7,
        50,
        vec![
            entry(10, 5, "node_modules", true),
            entry(11, 10, "tool", true),
            entry(12, 11, "src", true),
            entry(13, 12, "lib.rs", false),
            entry(14, 11, ".git", true),
        ],
    );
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
        usn_snapshot(r"C:\", 1, 1, vec![entry(10, 5, "work", true)]),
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
        &[usn_rename(11, 10, "renamed.txt", false)],
        &matcher,
        &mut store
    ));
    let idx = store
        .files()
        .iter()
        .position(|file| {
            file.is_alive() && store.pool_str(file.name_off, file.name_len) == "renamed.txt"
        })
        .unwrap();
    assert_eq!(store.created_ts(idx), Some(1_700_000_000));
}

// Compact IndexStore (`new_compact_usn`) parity tests.

type AliveFileRow = (String, String, bool, &'static str, Option<u64>, bool, bool);

fn alive_files_state(store: &IndexStore) -> Vec<AliveFileRow> {
    let mut out: Vec<_> = store
        .files()
        .iter()
        .enumerate()
        .filter(|(_, n)| n.is_alive())
        .map(|(i, _)| {
            let e = store.materialize_entry(i);
            (
                e.path.to_lowercase(),
                e.name,
                e.is_dir,
                e.category.label(),
                store.created_ts(i),
                e.is_hidden,
                e.is_system,
            )
        })
        .collect();
    out.sort();
    out
}

fn alive_dir_keys(store: &IndexStore) -> (usize, Vec<String>) {
    let mut dirs: Vec<String> = store
        .dirs()
        .iter()
        .enumerate()
        .filter(|(_, d)| d.alive)
        .map(|(i, _)| store.materialize_dir(i as u32).to_lowercase())
        .collect();
    dirs.sort();
    (store.dir_count(), dirs)
}

#[test]
fn compact_store_keeps_file_lookup_disabled_and_remove_path_matches_default() {
    let mut compact = IndexStore::new_compact_usn();
    let mut normal = IndexStore::new();
    assert!(normal.has_file_lookup());
    assert!(!compact.has_file_lookup());
    assert_ne!(compact.id(), normal.id());
    assert!(compact.revision() >= 1);

    let paths = [
        (r"D:\Work\SubDir", "Report.TXT"),
        (r"D:\Work\SubDir", "report_2.md"),
        (r"D:\Work\Other", "REPORT.txt"),
        (r"D:\Work", "QuarterlyNotes.docx"),
    ];
    for (dir, name) in paths {
        for store in [&mut compact, &mut normal] {
            store.ensure_dir_chain(Path::new(dir));
            let e = make_entry(
                &format!(r"{dir}\{name}"),
                name,
                dir,
                name.rsplit('.').next().unwrap_or(""),
                false,
            );
            store.upsert_entry_with_created(&e, Some(1_700_000_123));
        }
        assert!(!compact.has_file_lookup());
    }

    compact.compact_in_place();
    assert!(!compact.has_file_lookup(), "after compact_in_place");
    compact.shrink_to_fit();
    assert!(!compact.has_file_lookup(), "after shrink_to_fit");
    assert_eq!(alive_files_state(&compact), alive_files_state(&normal));

    // Mixed-case single-file removal and non-existent path removal.
    for target in [
        r"d:\work\subdir\report.txt",
        r"D:\Work\SUBDIR\not_there.txt",
    ] {
        compact.remove_path(Path::new(target));
        normal.remove_path(Path::new(target));
        assert!(!compact.has_file_lookup());
        assert_eq!(alive_files_state(&compact), alive_files_state(&normal));
        assert_eq!(compact.len(), normal.len());
    }

    // Subtree removal of a directory path.
    compact.remove_path(Path::new(r"D:\Work\SubDir"));
    normal.remove_path(Path::new(r"D:\Work\SubDir"));
    assert!(!compact.has_file_lookup());
    assert_eq!(alive_files_state(&compact), alive_files_state(&normal));
    assert_eq!(alive_dir_keys(&compact), alive_dir_keys(&normal));

    compact.clear();
    assert!(!compact.has_file_lookup(), "clear preserves compact mode");
    assert!(compact.is_empty());
}

#[test]
fn usn_compact_store_matches_default_store_across_full_event_lifecycle() {
    let root_frn = 0x0005_0000_0000_0005u64;
    let snapshot_fn = || {
        usn_snapshot(
            r"D:\",
            11,
            500,
            vec![
                entry(10, root_frn, "Work", true),
                entry(20, 10, "alpha", true),
                entry(21, 10, "beta", true),
                entry(22, 20, "nested", true),
                entry(23, 22, "deep_note.md", false),
                entry(24, 20, "top_report.txt", false),
                entry(25, 10, "RootMix.MD", false),
            ],
        )
    };
    let matcher = ExclusionMatcher::compile(&cfg_default()).unwrap();
    let roots = vec![PathBuf::from(r"D:\Work")];

    let mut normal_store = IndexStore::new();
    let mut compact_store = IndexStore::new_compact_usn();
    let mut normal_usn =
        UsnVolumeIndex::from_snapshot(snapshot_fn(), &roots, &matcher, &mut normal_store);
    let mut compact_usn =
        UsnVolumeIndex::from_snapshot(snapshot_fn(), &roots, &matcher, &mut compact_store);
    assert!(!compact_store.has_file_lookup());

    let check_parity = |step: &str,
                        n_store: &IndexStore,
                        c_store: &IndexStore,
                        _n_usn: &UsnVolumeIndex,
                        c_usn: &UsnVolumeIndex| {
        assert!(
            !c_store.has_file_lookup(),
            "[{step}] compact store must never allocate FileLookup"
        );
        assert_eq!(
            alive_files_state(c_store),
            alive_files_state(n_store),
            "[{step}] alive files mismatch"
        );
        assert_eq!(c_store.len(), n_store.len(), "[{step}] len mismatch");
        assert_eq!(
            alive_dir_keys(c_store),
            alive_dir_keys(n_store),
            "[{step}] dirs mismatch"
        );
        assert!(c_usn.estimated_bytes() > 0);
        for q in ["report", "note", "季度", "alpha", "work"] {
            let generation = AtomicU64::new(1);
            let mru = HashMap::new();
            let run = |s: &IndexStore| {
                SearchEngine::new()
                    .search_with_scores(s, q, FileCategory::All, 50, &mru, &generation, 1)
                    .unwrap()
            };
            let mut n_hits = run(n_store);
            let mut c_hits = run(c_store);
            n_hits.0.sort_by(|a, b| a.0.id.cmp(&b.0.id));
            c_hits.0.sort_by(|a, b| a.0.id.cmp(&b.0.id));
            assert_eq!(n_hits.1, c_hits.1, "[{step}] search counts for {q}");
            let project = |v: Vec<(nianova_ext_sdk::SearchResultItem, i64)>| {
                v.into_iter()
                    .map(|(item, score)| {
                        let fe = item.file_entry.unwrap();
                        (item.id, fe.path, fe.name, fe.parent_dir, score)
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                project(c_hits.0),
                project(n_hits.0),
                "[{step}] search hits for {q}"
            );
        }
    };

    check_parity(
        "snapshot",
        &normal_store,
        &compact_store,
        &normal_usn,
        &compact_usn,
    );

    // 1. Repeated directory Create (twice in one batch, then again later): no duplicate live Folder slots.
    let batches: Vec<Vec<UsnRecordEvent>> = vec![
        vec![
            UsnRecordEvent::Create(entry(20, 10, "alpha", true)),
            UsnRecordEvent::Create(entry(20, 10, "alpha", true)),
            UsnRecordEvent::Create(entry(26, 10, "gamma", true)),
        ],
        vec![
            UsnRecordEvent::Create(entry(20, 10, "alpha", true)),
            UsnRecordEvent::CreatedAt(entry(30, 20, "季度报告.txt", false), 1_700_111_000),
            UsnRecordEvent::Create(entry(31, 20, "PlainNote.txt", false)),
        ],
        vec![usn_rename(30, 20, "季度报告_v2.txt", false)],
        // BasicInfoChange on a tracked leaf (visibility flag change while still allowed).
        vec![UsnRecordEvent::BasicInfoChange(usn_entry(
            30,
            20,
            "季度报告_v2.txt",
            false,
            true,
        ))],
        // Subtree rename of directory alpha -> alpha_renamed.
        vec![usn_rename(20, 10, "alpha_renamed", true)],
        // Delete one leaf and a whole directory subtree (gamma).
        vec![
            UsnRecordEvent::Delete { frn: 31 },
            UsnRecordEvent::Delete { frn: 26 },
        ],
    ];

    for (i, batch) in batches.iter().enumerate() {
        assert_eq!(
            normal_usn.apply_events(batch, &matcher, &mut normal_store),
            compact_usn.apply_events(batch, &matcher, &mut compact_store),
            "apply_events return value mismatch at batch {i}"
        );
        if i == 1 {
            assert_eq!(
                normal_usn.apply_events(
                    &[UsnRecordEvent::Create(entry(20, 10, "alpha", true))],
                    &matcher,
                    &mut normal_store,
                ),
                compact_usn.apply_events(
                    &[UsnRecordEvent::Create(entry(20, 10, "alpha", true))],
                    &matcher,
                    &mut compact_store,
                )
            );
        }
        check_parity(
            &format!("batch {i}"),
            &normal_store,
            &compact_store,
            &normal_usn,
            &compact_usn,
        );
    }

    // No duplicate live alpha_renamed Folder slot.
    let alpha_slots = compact_store
        .files()
        .iter()
        .filter(|f| {
            f.is_alive()
                && f.is_dir()
                && compact_store
                    .pool_str(f.name_off, f.name_len)
                    .eq_ignore_ascii_case("alpha_renamed")
        })
        .count();
    assert_eq!(
        alpha_slots, 1,
        "exactly one live Folder slot for alpha_renamed"
    );

    // created_ts must survive leaf rename AND BasicInfoChange on compact store.
    let created_after = compact_store
        .files()
        .iter()
        .enumerate()
        .find(|(_, f)| {
            f.is_alive() && compact_store.pool_str(f.name_off, f.name_len) == "季度报告_v2.txt"
        })
        .and_then(|(i, _)| compact_store.created_ts(i));
    assert_eq!(
        created_after,
        Some(1_700_111_000),
        "created_ts preserved on compact store"
    );

    // Compact store compaction + remap keeps UsnVolumeIndex consistent for subsequent events.
    let remap = compact_store.compact_in_place_with_remap();
    compact_usn.remap_store_indices(&remap);
    compact_store.shrink_to_fit();
    assert!(!compact_store.has_file_lookup());
    assert_eq!(
        compact_usn.apply_events(
            &[UsnRecordEvent::Create(entry(
                32,
                20,
                "post_compact.txt",
                false
            ))],
            &matcher,
            &mut compact_store,
        ),
        normal_usn.apply_events(
            &[UsnRecordEvent::Create(entry(
                32,
                20,
                "post_compact.txt",
                false
            ))],
            &matcher,
            &mut normal_store,
        )
    );
    check_parity(
        "after compact + remap + new create",
        &normal_store,
        &compact_store,
        &normal_usn,
        &compact_usn,
    );
}

#[test]
fn usn_compact_store_directory_basic_info_hidden_and_name_change_parity() {
    let root_frn = 0x0005_0000_0000_0005u64;
    let make_snap = || {
        usn_snapshot(
            r"D:\",
            12,
            10,
            vec![
                entry(10, root_frn, "Work", true),
                entry(20, 10, "sub", true),
                entry(21, 20, "inner", true),
                entry(22, 21, "deep.txt", false),
                entry(23, 20, "mid.txt", false),
            ],
        )
    };
    let cfg = ExclusionConfig {
        exclude_hidden: true,
        exclude_system: true,
        ..cfg_default()
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    let roots = vec![PathBuf::from(r"D:\Work")];
    let mut ns = IndexStore::new();
    let mut cs = IndexStore::new_compact_usn();
    let mut nu = UsnVolumeIndex::from_snapshot(make_snap(), &roots, &matcher, &mut ns);
    let mut cu = UsnVolumeIndex::from_snapshot(make_snap(), &roots, &matcher, &mut cs);

    let basic = |frn, parent, name, is_dir, hidden| {
        UsnRecordEvent::BasicInfoChange(usn_entry(frn, parent, name, is_dir, hidden))
    };
    let events = vec![
        // Hide directory 20 -> subtree pruned; unhide -> restored; rename via BasicInfoChange.
        basic(20, 10, "sub", true, true),
        basic(20, 10, "sub", true, false),
        basic(20, 10, "sub_renamed", true, false),
        // Hide and unhide a nested leaf file inside restored subtree.
        basic(22, 21, "deep.txt", false, true),
        basic(22, 21, "deep.txt", false, false),
    ];

    for (i, ev) in events.into_iter().enumerate() {
        nu.apply_events(std::slice::from_ref(&ev), &matcher, &mut ns);
        cu.apply_events(std::slice::from_ref(&ev), &matcher, &mut cs);
        assert!(!cs.has_file_lookup());
        assert_eq!(
            alive_files_state(&cs),
            alive_files_state(&ns),
            "files mismatch after BasicInfoChange #{i}"
        );
        assert_eq!(cs.len(), ns.len());
        assert_eq!(alive_dir_keys(&cs), alive_dir_keys(&ns));
    }

    // Unhiding a previously hidden directory (was_visible=false) defers subtree restoration to a
    // full refresh via needs_refresh, identically on both normal and compact stores.
    assert!(nu.needs_refresh());
    assert_eq!(nu.needs_refresh(), cu.needs_refresh());
}
