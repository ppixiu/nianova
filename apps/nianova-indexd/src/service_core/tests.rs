use nianova_index::exclusion_config_to_dto;

use super::*;

#[test]
fn extract_windows_drive_root_parses_standard_and_extended_paths() {
    assert_eq!(extract_windows_drive_root(r"d:\Docs"), Some("D:\\".into()));
    assert_eq!(
        extract_windows_drive_root(r"c:/Work/a"),
        Some("C:\\".into())
    );
    assert_eq!(extract_windows_drive_root(r"e:"), Some("E:\\".into()));
    assert_eq!(
        extract_windows_drive_root(r"\\?\F:\Projects"),
        Some("F:\\".into())
    );
    assert_eq!(extract_windows_drive_root(r"\\server\share"), None);
    assert_eq!(extract_windows_drive_root(r"\\?\UNC\server\share"), None);
    assert_eq!(extract_windows_drive_root("/tmp/docs"), None);
    assert_eq!(extract_windows_drive_root("relative"), None);
}

#[test]
fn split_roots_groups_case_insensitively_by_volume() {
    let roots = vec![
        PathBuf::from(r"d:\Docs"),
        PathBuf::from(r"c:\Users"),
        PathBuf::from(r"D:\Projects"),
        PathBuf::from(r"\\server\share"),
    ];
    let groups = split_roots_by_volume(&roots);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].0.as_deref(), Some("D:\\"));
    assert_eq!(groups[0].1.len(), 2);
    assert_eq!(groups[1].0.as_deref(), Some("C:\\"));
    assert_eq!(groups[2].0, None);
}

#[test]
fn merge_scored_hits_dedups_and_decrements_counts() {
    let entry = nianova_ext_sdk::FileEntry {
        id: 1,
        name: "report.docx".into(),
        path: r"D:\Docs\report.docx".into(),
        parent_dir: r"D:\Docs".into(),
        extension: "docx".into(),
        category: FileCategory::Document,
        size_bytes: 100,
        modified_ts: 1,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };
    let item_a = SearchResultItem {
        id: "file:1".into(),
        title: "report.docx".into(),
        subtitle: r"D:\Docs".into(),
        kind_label: "文档".into(),
        icon_key: None,
        file_entry: Some(entry),
        command_id: None,
        payload: None,
        score: 500,
        is_top_row: false,
        source_name: "index".into(),
        placement: None,
        secondary_actions: Vec::new(),
    };
    let mut item_b = item_a.clone();
    item_b.id = "file:2".into();
    let mut c1 = CategoryCounts::default();
    c1.inc(FileCategory::Document);
    let mut c2 = CategoryCounts::default();
    c2.inc(FileCategory::Document);

    let (hits, merged_counts) =
        merge_scored_hits(vec![(item_a, 500)], c1, vec![(item_b, 900)], c2, 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].score, 900);
    assert_eq!(merged_counts.all, 1);
    assert_eq!(merged_counts.document, 1);
}

#[test]
fn validate_index_root_rejects_unc_device_and_relative_paths() {
    for bad in [
        "",
        "   ",
        "relative\\dir",
        r"\\server\share",
        r"\\?\UNC\server\share",
        r"\\.\COM1",
        r"\\?\Volume{abc}\",
        "D:",
        "C:\0bad",
    ] {
        assert!(
            validate_index_root(bad).is_err(),
            "expected validate_index_root to reject {bad:?}"
        );
    }

    assert_eq!(validate_index_root(r"D:\").unwrap(), PathBuf::from(r"D:\"));
    assert_eq!(
        validate_index_root(r"D:\Work").unwrap(),
        PathBuf::from(r"D:\Work")
    );
    assert_eq!(
        validate_index_root(r"\\?\D:\Work").unwrap(),
        PathBuf::from(r"\\?\D:\Work")
    );
}

#[test]
fn set_roots_rejects_invalid_and_oversized_lists() {
    let state = Arc::new(IndexdState::new().unwrap());
    for (roots, expected) in [
        (vec![r"\\server\share".into()], "invalid_root"),
        (
            (0..=MAX_ROOTS).map(|i| format!(r"C:\r{i}")).collect(),
            "too_many_roots",
        ),
    ] {
        let response = state.handle_request(IndexRequest::SetRoots { roots });
        assert!(matches!(response, IndexResponse::Error { ref code, .. } if code == expected));
    }
}

fn insert_usn_doc(store: &mut nianova_index::IndexStore, parent: u32, name: &str) {
    store.insert_file(
        parent,
        name,
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
}

fn incremental_service_fixture() -> Arc<IndexdState> {
    let state = Arc::new(IndexdState::new().unwrap());
    let roots = [PathBuf::from(r"R:\documents"), PathBuf::from(r"S:\work")];
    *state.roots.write() = roots.to_vec();
    for (root, name) in roots.iter().zip(["alpha.txt", "beta.txt"]) {
        let volume = extract_windows_drive_root(&root.to_string_lossy()).unwrap();
        let mut store = state.usn_store.write();
        let parent = {
            let volume_dir = store.insert_dir(nianova_index::NO_PARENT, &volume, false, false);
            store.insert_dir(
                volume_dir,
                &root.file_name().unwrap().to_string_lossy(),
                false,
                false,
            )
        };
        insert_usn_doc(&mut store, parent, name);
        state.store_usn_counts(store.file_count(), store.dir_count());
        let mut layout = state.volumes.write();
        layout
            .usn_volumes
            .insert(volume.clone(), vec![root.clone()]);
        layout
            .statuses
            .push(VolumeBackendStatusDto::UsnMft { volume });
    }
    state
}

fn set_service_roots(state: &Arc<IndexdState>, roots: &[&str]) {
    assert_eq!(
        state.handle_request(IndexRequest::SetRoots {
            roots: roots.iter().map(|root| (*root).to_owned()).collect(),
        }),
        IndexResponse::Ack
    );
}

fn request_status(state: &Arc<IndexdState>) -> IndexStatusDto {
    let IndexResponse::Status(status) = state.handle_request(IndexRequest::GetStatus) else {
        panic!("expected status response");
    };
    status
}

#[test]
fn set_roots_prunes_only_the_removed_scope() {
    let state = incremental_service_fixture();
    assert_eq!(
        state.handle_request(IndexRequest::SetPaused { paused: true }),
        IndexResponse::Ack
    );
    set_service_roots(&state, &[r"R:\documents\sub", r"S:\work"]);
    let status = request_status(&state);
    assert_eq!(status.file_count, 1);
    assert!(!status.is_scanning);
    for (query, expected_hits) in [("alpha.txt", 0), ("beta.txt", 1)] {
        let response = state.handle_request(IndexRequest::Query {
            request_id: 7,
            query: query.into(),
            category: FileCategory::Document,
            limit: 10,
            mru_boost: Vec::new(),
        });
        let IndexResponse::QueryResult {
            request_id, hits, ..
        } = response
        else {
            panic!("expected query response");
        };
        assert_eq!(request_id, 7);
        assert_eq!(hits.len(), expected_hits, "{query}");
    }
}

#[test]
fn set_exclusions_prunes_unknown_sizes_while_paused() {
    let state = incremental_service_fixture();
    assert_eq!(
        state.handle_request(IndexRequest::SetPaused { paused: true }),
        IndexResponse::Ack
    );
    assert_eq!(request_status(&state).file_count, 2);
    let limits = ExclusionConfig {
        rules: Vec::new(),
        exclude_hidden: false,
        exclude_system: true,
        max_file_size_bytes: Some(1),
    };
    let response = state.handle_request(IndexRequest::SetExclusions {
        config: exclusion_config_to_dto(&limits),
    });
    assert!(matches!(response, IndexResponse::ExclusionsApplied(_)));
    let status = request_status(&state);
    assert_eq!(status.file_count, 0);
    assert!(status.is_paused);
    assert!(!status.is_scanning);
}

#[test]
fn usn_recovery_backs_off_then_falls_back() {
    assert_eq!(
        decide_usn_recovery_step(1),
        UsnRecoveryStep::RetryInPlace {
            attempt: 1,
            backoff: Duration::from_millis(200),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(2),
        UsnRecoveryStep::RetryInPlace {
            attempt: 2,
            backoff: Duration::from_millis(500),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(3),
        UsnRecoveryStep::RetryInPlace {
            attempt: 3,
            backoff: Duration::from_millis(1000),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(4),
        UsnRecoveryStep::FallbackAfterExhaustedRetries
    );
    // Beyond 3 retries stays in fallback (never loops back into retry).
    assert_eq!(
        decide_usn_recovery_step(5),
        UsnRecoveryStep::FallbackAfterExhaustedRetries
    );
}
