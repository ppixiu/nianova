use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::*;
use crate::usn_store::UsnVolumeIndex;

#[test]
fn m2_1_path_separator_queries_and_generation_cancellation() {
    let mut store = IndexStore::new();
    let work = store.insert_dir(NO_PARENT, "work", false, false);
    let docs = store.insert_dir(work, "docs", false, false);
    let other = store.insert_dir(work, "other", false, false);
    insert_files(
        &mut store,
        docs,
        &[("report_final.md", "md", FileCategory::Document, 0, 0)],
    );
    insert_files(
        &mut store,
        other,
        &[("sample.md", "md", FileCategory::Document, 0, 0)],
    );
    insert_files(
        &mut store,
        work,
        &[("docs_overview.md", "md", FileCategory::Document, 0, 0)],
    );

    let engine = SearchEngine::new();
    for (queries, label) in [
        (
            [
                "work/docs/report",
                r"work\docs\report",
                "work//docs//report",
            ]
            .as_slice(),
            "query",
        ),
        (
            ["work/docs", r"work\docs\", "WORK//DOCS//"].as_slice(),
            "dir query",
        ),
    ] {
        for q in queries {
            let titles = search_titles(&engine, &store, q, FileCategory::All, 20);
            assert!(
                titles.iter().any(|t| t == "report_final.md"),
                "{label} {q} missed report_final.md: {titles:?}"
            );
        }
    }

    // Pre-cancelled generation must return None immediately.
    assert!(
        engine
            .search(
                &store,
                "work/docs",
                FileCategory::All,
                10,
                &HashMap::new(),
                &AtomicU64::new(99),
                1,
            )
            .is_none()
    );

    // Mid-walk cancellation: many directories so visit_directory_keys crosses multiple checks.
    let big_root = store.insert_dir(NO_PARENT, "deep", false, false);
    for i in 0..40_000 {
        store.insert_dir(big_root, &format!("dir_{i:05}"), false, false);
    }
    let latest = Arc::new(AtomicU64::new(1));
    let latest_clone = Arc::clone(&latest);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1));
        latest_clone.store(2, Ordering::Relaxed);
    });
    let res = engine.search(
        &store,
        "deep/dir_zz/report",
        FileCategory::All,
        10,
        &HashMap::new(),
        &latest,
        1,
    );
    handle.join().unwrap();
    assert!(res.is_none(), "mid-walk cancelled search must return None");
}

#[test]
fn m2_3_nested_root_leaf_ops_under_excluded_ancestor_all_work() {
    // Root nested under an excluded preset directory (node_modules).
    // Create, Rename, and BasicInfoChange for leaf files must all resolve parent chains.
    let matcher = ExclusionMatcher::compile(&ExclusionConfig {
        exclude_hidden: true,
        ..ExclusionConfig::default()
    })
    .unwrap();
    let roots = [PathBuf::from(r"D:\node_modules\tool")];
    let mut store = IndexStore::new();
    let mut usn = UsnVolumeIndex::from_snapshot(
        usn_snapshot(
            r"D:\",
            1,
            10,
            vec![
                usn_entry(10, 5, "node_modules", true, false),
                usn_entry(11, 10, "tool", true, false),
                usn_entry(12, 11, "src", true, false),
            ],
        ),
        &roots,
        &matcher,
        &mut store,
    );

    // Rename leaf into src/ from volume root.
    assert!(usn.apply_events(
        &[UsnRecordEvent::Create(usn_entry(
            20,
            11,
            "moved_in.rs",
            false,
            false
        ))],
        &matcher,
        &mut store,
    ));
    assert!(
        store
            .find_file_index(
                store.dir_id_by_path("d:/node_modules/tool").unwrap(),
                "moved_in.rs",
                false
            )
            .is_some(),
        "Create under nested root must index file"
    );

    assert!(usn.apply_events(
        &[usn_rename(20, 12, "renamed.rs", false)],
        &matcher,
        &mut store,
    ));
    let src_id = store.dir_id_by_path("d:/node_modules/tool/src").unwrap();
    let renamed_idx = store.find_file_index(src_id, "renamed.rs", false);
    assert!(
        renamed_idx.is_some(),
        "Rename under nested root must move file into src/"
    );

    assert!(usn.apply_events(
        &[UsnRecordEvent::BasicInfoChange(usn_entry(
            20,
            12,
            "renamed.rs",
            false,
            true
        ))],
        &matcher,
        &mut store,
    ));
    assert!(
        store.find_file_index(src_id, "renamed.rs", false).is_none(),
        "BasicInfoChange hidden=true must hide file from store"
    );
    assert!(usn.apply_events(
        &[UsnRecordEvent::BasicInfoChange(usn_entry(
            20,
            12,
            "renamed.rs",
            false,
            false
        ))],
        &matcher,
        &mut store,
    ));
    assert!(
        store.find_file_index(src_id, "renamed.rs", false).is_some(),
        "BasicInfoChange unhide must restore file"
    );
}
