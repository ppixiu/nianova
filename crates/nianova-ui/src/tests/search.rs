use crate::*;
use nianova_ext_sdk::FileCategory;

#[test]
fn effective_category_respects_quick_mode_and_preserves_full_mode() {
    use runtime::SearchMode;
    use search_window::effective_category;

    for category in [
        FileCategory::All,
        FileCategory::App,
        FileCategory::Document,
        FileCategory::Code,
        FileCategory::Image,
        FileCategory::Other,
    ] {
        assert_eq!(
            effective_category(SearchMode::Quick, category),
            FileCategory::All
        );
        assert_eq!(effective_category(SearchMode::Full, category), category);
    }
}

#[test]
fn should_auto_clear_query_handles_boundaries() {
    use search_window::should_auto_clear_query;
    use std::time::Duration;

    assert!(!should_auto_clear_query(None, None, false));
    assert!(!should_auto_clear_query(
        Some(Duration::from_secs(100)),
        Some(0),
        false
    ));
    assert!(!should_auto_clear_query(None, Some(0), true));
    assert!(!should_auto_clear_query(None, Some(60), true));
    assert!(!should_auto_clear_query(
        Some(Duration::from_secs(3600)),
        None,
        true
    ));
    assert!(should_auto_clear_query(Some(Duration::ZERO), Some(0), true));
    assert!(should_auto_clear_query(
        Some(Duration::from_millis(1)),
        Some(0),
        true
    ));
    assert!(!should_auto_clear_query(
        Some(Duration::from_millis(59_999)),
        Some(60),
        true
    ));
    assert!(should_auto_clear_query(
        Some(Duration::from_secs(60)),
        Some(60),
        true
    ));
    assert!(should_auto_clear_query(
        Some(Duration::from_secs(61)),
        Some(60),
        true
    ));
}

#[test]
fn parse_auto_clear_secs_validates_range_and_format() {
    use settings_window::parse_auto_clear_secs;

    assert_eq!(parse_auto_clear_secs("0"), Ok(0));
    assert_eq!(parse_auto_clear_secs(" 60 "), Ok(60));
    assert_eq!(parse_auto_clear_secs("86400"), Ok(86400));
    for invalid in ["", "   ", "-1", "86401", "abc", "1.5", "4294967296"] {
        assert!(parse_auto_clear_secs(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn compute_result_row_height_scales_monotonically_with_floor() {
    use search_window::compute_result_row_height;

    assert_eq!(compute_result_row_height(10.0), 58.0);
    assert_eq!(compute_result_row_height(14.0), 58.0);
    let at_16 = compute_result_row_height(16.0);
    let at_20 = compute_result_row_height(20.0);
    let at_28 = compute_result_row_height(28.0);
    assert!(at_16 >= 58.0);
    assert!(at_20 > at_16);
    assert!(at_28 > at_20);
    assert_eq!(at_28, 116.0);
}

#[test]
fn context_action_grouping_and_pin_ordering_helpers() {
    use nianova_ext_sdk::{
        ActionGroup, ContextActionContribution, ContextMenuPolicy, FilePredicate,
        ResolvedContextAction,
    };
    use search_window::group_actions_by_extension;
    use settings_features::{
        group_resolved_actions_by_extension, move_pinned_action, toggle_pinned_action,
    };

    let make = |ext_id: &str, ext_name: &str, id: &str| ResolvedContextAction {
        action: ContextActionContribution {
            id: id.to_owned(),
            command_id: format!("{ext_id}.cmd"),
            label: id.to_owned(),
            group: ActionGroup::Advanced,
            source_name: ext_name.to_owned(),
            predicate: FilePredicate::Any,
            order: 0,
        },
        extension_id: ext_id.to_owned(),
        extension_name: ext_name.to_owned(),
        pinned: false,
    };

    let actions = vec![
        make("alpha.one", "插件甲", "a1"),
        make("beta.two", "插件乙", "b1"),
        make("alpha.one", "插件甲", "a2"),
    ];
    let grouped = group_actions_by_extension(actions.clone());
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0].0, "插件甲");
    assert_eq!(
        grouped[0]
            .1
            .iter()
            .map(|r| r.action.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a1", "a2"]
    );
    assert_eq!(grouped[1].0, "插件乙");
    assert_eq!(
        group_resolved_actions_by_extension(actions).len(),
        grouped.len()
    );

    let policy = ContextMenuPolicy::default();
    let policy = toggle_pinned_action(&policy, "a1");
    let policy = toggle_pinned_action(&policy, "b1");
    let policy = toggle_pinned_action(&policy, "a2");
    assert_eq!(policy.pinned_action_ids, vec!["a1", "b1", "a2"]);

    let moved_up = move_pinned_action(&policy, "a2", -1);
    assert_eq!(moved_up.pinned_action_ids, vec!["a1", "a2", "b1"]);
    let clamped_up = move_pinned_action(&moved_up, "a1", -1);
    assert_eq!(clamped_up.pinned_action_ids, vec!["a1", "a2", "b1"]);
    let moved_down = move_pinned_action(&clamped_up, "a1", 1);
    assert_eq!(moved_down.pinned_action_ids, vec!["a2", "a1", "b1"]);
    let unpinned = toggle_pinned_action(&moved_down, "a1");
    assert_eq!(unpinned.pinned_action_ids, vec!["a2", "b1"]);
}

#[test]
fn preview_extension_groups_detect_contention_and_routes() {
    use settings_features::{PreviewCandidateItem, build_preview_extension_groups};
    use std::collections::BTreeMap;

    let candidates = vec![
        PreviewCandidateItem {
            id: "alpha.pdf".into(),
            extension_id: "alpha.reader".into(),
            extension_name: "阅读器甲".into(),
            priority: 5,
            is_custom_view: false,
            supported_extensions: vec![".PDF".into(), "md".into(), "pdf".into()],
        },
        PreviewCandidateItem {
            id: "beta.pdf".into(),
            extension_id: "beta.reader".into(),
            extension_name: "阅读器乙".into(),
            priority: 20,
            is_custom_view: true,
            supported_extensions: vec!["pdf".into()],
        },
    ];
    let mut routes = BTreeMap::new();
    routes.insert("pdf".to_owned(), "alpha.pdf".to_owned());

    let groups = build_preview_extension_groups(&candidates, &routes);
    assert_eq!(groups.len(), 2);
    // Contested extension comes first.
    assert_eq!(groups[0].ext, "pdf");
    assert!(groups[0].is_contested);
    assert_eq!(groups[0].selected_route.as_deref(), Some("alpha.pdf"));
    assert_eq!(
        groups[0]
            .candidates
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        vec!["beta.pdf", "alpha.pdf"]
    );
    assert_eq!(groups[1].ext, "md");
    assert!(!groups[1].is_contested);
    assert_eq!(groups[1].selected_route, None);
}

#[test]
fn text_stream_sliding_window_caps_resident_chunks() {
    use nianova_ext_sdk::TextChunk;
    use search_window::push_sliding_chunk;
    use std::collections::VecDeque;

    let mut chunks = VecDeque::new();
    for i in 0..6u64 {
        let dropped = push_sliding_chunk(
            &mut chunks,
            TextChunk {
                text: format!("chunk-{i}"),
                start_offset: i * 10,
                next_offset: (i + 1) * 10,
                total_size: 100,
                eof: i == 5,
            },
            4,
        );
        assert_eq!(dropped, i >= 4);
    }
    assert_eq!(chunks.len(), 4);
    assert_eq!(chunks.front().unwrap().start_offset, 20);
    assert_eq!(chunks.back().unwrap().next_offset, 60);
    assert!(chunks.back().unwrap().eof);
}

#[test]
fn should_extract_shell_icon_matches_apps_and_executables_only() {
    use nianova_ext_sdk::FileEntry;
    use search_window::should_extract_shell_icon;

    let make = |ext: &str, category: FileCategory, is_dir: bool| FileEntry {
        id: 1,
        name: "sample".into(),
        path: r"C:\sample".into(),
        parent_dir: r"C:\".into(),
        extension: ext.into(),
        category,
        size_bytes: 0,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    };

    assert!(should_extract_shell_icon(&make(
        "",
        FileCategory::App,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "exe",
        FileCategory::Other,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        ".LNK",
        FileCategory::Other,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "url",
        FileCategory::Other,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "msi",
        FileCategory::Archive,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "cpl",
        FileCategory::Other,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "msc",
        FileCategory::Other,
        false
    )));
    assert!(should_extract_shell_icon(&make(
        "appref-ms",
        FileCategory::Other,
        false
    )));
    assert!(!should_extract_shell_icon(&make(
        "exe",
        FileCategory::App,
        true
    )));
    assert!(!should_extract_shell_icon(&make(
        "rs",
        FileCategory::Code,
        false
    )));
    assert!(!should_extract_shell_icon(&make(
        "pdf",
        FileCategory::Document,
        false
    )));
    assert!(!should_extract_shell_icon(&make(
        "png",
        FileCategory::Image,
        false
    )));
}

#[test]
fn shell_app_aumid_from_item_matches_only_shell_launcher_rows() {
    use nianova_ext_sdk::{FileEntry, SearchResultItem};
    use search_window::shell_app_aumid_from_item;

    let entry = FileEntry {
        id: 1,
        name: "sample.exe".into(),
        path: r"C:\sample.exe".into(),
        parent_dir: r"C:\".into(),
        extension: "exe".into(),
        category: FileCategory::App,
        size_bytes: 0,
        modified_ts: 0,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };
    let make =
        |id: &str, file_entry: Option<FileEntry>, command_id: Option<&str>| SearchResultItem {
            id: id.into(),
            title: String::new(),
            subtitle: String::new(),
            kind_label: String::new(),
            icon_key: None,
            file_entry,
            command_id: command_id.map(str::to_owned),
            payload: None,
            score: 0,
            is_top_row: false,
            source_name: String::new(),
        };

    assert_eq!(
        shell_app_aumid_from_item(&make(
            "shell-app: Microsoft.WindowsCalculator_8wekyb3d8bbwe!App ",
            None,
            None
        )),
        Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App")
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:   ", None, None)),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:", None, None)),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:Calc!App", Some(entry), None)),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:Calc!App", None, Some("cmd.open"))),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("provider:shell-app:Calc", None, None)),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("file:shell-app:Calc", None, None)),
        None
    );
}

#[cfg(windows)]
#[test]
fn app_discovery_directory_exclusion_applies_to_builtin_and_manual_roots() {
    use nianova_index::{ExclusionConfig, ExclusionRule, ExclusionRuleKind, FallbackIndexEngine};
    use nianova_platform::{AppDiscoveryOptions, windows::WindowsFileOps};
    let tmp = tempfile::tempdir().unwrap();
    let install = tmp.path().join("install");
    let excluded = install.join("private");
    std::fs::create_dir_all(&excluded).unwrap();
    std::fs::write(excluded.join("secret.exe"), []).unwrap();
    std::fs::write(install.join("visible.exe"), []).unwrap();
    let config = ExclusionConfig {
        rules: vec![ExclusionRule {
            id: "test-private".into(),
            kind: ExclusionRuleKind::Directory,
            pattern: excluded.to_string_lossy().into_owned(),
            enabled: true,
            source_pack: None,
        }],
        ..Default::default()
    };
    let options = AppDiscoveryOptions {
        install_roots: vec![install.clone()],
        ..Default::default()
    };
    let apps = crate::runtime::discover_scope_apps(&WindowsFileOps, &options, &config);
    assert!(apps.iter().any(|entry| entry.name == "visible"));
    assert!(!apps.iter().any(|entry| entry.name == "secret"));
    let store = FallbackIndexEngine::new(config).unwrap();
    store.start_full_scan(vec![excluded]);
    let (results, _) = store
        .search(
            "secret",
            FileCategory::All,
            10,
            &Default::default(),
            store.next_query_gen(),
        )
        .unwrap();
    assert!(results.is_empty());
}

#[test]
fn shell_launcher_honors_package_directory_exclusion() {
    use nianova_index::{ExclusionConfig, ExclusionMatcher, ExclusionRule, ExclusionRuleKind};
    use nianova_platform::{BuiltinAppScope, DiscoveredApp, DiscoveredAppTarget};
    let matcher = ExclusionMatcher::compile(&ExclusionConfig {
        rules: vec![ExclusionRule {
            id: "test-package".into(),
            kind: ExclusionRuleKind::Directory,
            pattern: "D:/Packages/Excluded".into(),
            enabled: true,
            source_pack: None,
        }],
        ..Default::default()
    })
    .unwrap();
    let candidate = |root: &str| DiscoveredApp {
        target: DiscoveredAppTarget::Shell {
            aumid: "Editor.Package!App".into(),
            display_name: "Editor".into(),
        },
        scope: BuiltinAppScope::InstalledApps,
        root: root.into(),
        launch_target: None,
        activity_ts: 0,
    };
    assert!(crate::runtime::launcher_is_allowed(
        &candidate("D:/Packages/Allowed"),
        &matcher
    ));
    assert!(!crate::runtime::launcher_is_allowed(
        &candidate("D:/Packages/Excluded/Version"),
        &matcher
    ));
    assert!(!crate::runtime::launcher_is_allowed(
        &candidate(""),
        &matcher
    ));
}
