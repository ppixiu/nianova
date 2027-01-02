use super::*;

#[test]
fn preset_packs_compile_and_contain_expected_entries() {
    let packs = preset_rule_packs();
    assert_eq!(packs.len(), 45);
    let ids: std::collections::HashSet<_> = packs.iter().map(|rule| &rule.id).collect();
    assert_eq!(ids.len(), packs.len());
    let cfg = ExclusionConfig {
        rules: packs,
        exclude_hidden: false,
        exclude_system: true,
        max_file_size_bytes: None,
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();

    // New "sys" rules protect system/cache directories without excluding
    // ordinary files with the same names or explicit non-system drive roots.
    for (path, name) in [
        (r"C:\Windows", "Windows"),
        (r"C:\ProgramData", "ProgramData"),
        (r"C:\Users\me\AppData\Local\Temp", "Temp"),
        (r"C:\PerfLogs", "PerfLogs"),
        (r"C:\$Extend", "$Extend"),
        (
            r"C:\Users\me\AppData\Local\Microsoft\EdgeWebView",
            "EdgeWebView",
        ),
    ] {
        assert!(
            matcher.should_exclude_dir(Path::new(path), name, false, false),
            "protected directory should be excluded: {path}"
        );
    }
    for (path, name) in [
        (r"D:\notes\Windows", "Windows"),
        (r"D:\notes\ProgramData", "ProgramData"),
    ] {
        assert!(
            !matcher.should_exclude_file(Path::new(path), name, "", 10, false, false),
            "plain file with protected name must not be excluded: {path}"
        );
    }
    assert!(
        !matcher.should_exclude_root_dir(Path::new(r"D:\"), ""),
        "explicit drive root D:\\ must not be excluded by preset rules"
    );

    for (path, name, expected) in [
        (r"C:\proj\node_modules", "node_modules", true),
        (r"C:\proj\.git", ".git", true),
        (r"C:\proj\target", "target", false),
        (r"C:\proj\__pycache__", "__pycache__", true),
        (r"C:\$RECYCLE.BIN", "$RECYCLE.BIN", true),
        (
            r"C:\System Volume Information",
            "System Volume Information",
            true,
        ),
    ] {
        assert_eq!(
            matcher.should_exclude_dir(Path::new(path), name, false, false),
            expected,
            "dir {name}"
        );
    }

    for (path, name, ext, expected) in [
        (r"C:\a\foo.tmp", "foo.tmp", "tmp", true),
        (r"C:\a\~$doc.docx", "~$doc.docx", "docx", true),
        (r"C:\a\bar.cache", "bar.cache", "cache", true),
        (r"C:\a\bar.WAL", "bar.WAL", "WAL", true),
        (r"C:\a\Thumbs.db", "Thumbs.db", "db", true),
        (r"C:\a\report.docx", "report.docx", "docx", false),
    ] {
        assert_eq!(
            matcher.should_exclude_file(Path::new(path), name, ext, 10, false, false),
            expected,
            "file {name}"
        );
    }
}

#[test]
fn exclusion_matcher_rules_and_edge_cases() {
    let cfg = ExclusionConfig {
        rules: vec![
            rule("d1", ExclusionRuleKind::Directory, r"C:\Temp\", true),
            rule("d2", ExclusionRuleKind::Directory, r"C:\Disabled", false),
            rule("g1", ExclusionRuleKind::GlobPattern, "node_modules", true),
            rule("g2", ExclusionRuleKind::GlobPattern, "*.TMP", true),
            rule("g3", ExclusionRuleKind::GlobPattern, "build/output", true),
            rule("e1", ExclusionRuleKind::Extension, ".ISO", true),
        ],
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: Some(100),
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();

    // Directory prefix avoids false sibling match (C:\Temp vs C:\Template).
    for (path, name, expected) in [
        (r"C:\temp", "temp", true),
        ("c:/TEMP/sub", "sub", true),
        (r"C:\Template", "Template", false),
        (r"C:\Disabled", "Disabled", false),
        (r"C:\repo\build\output", "output", true),
        (r"C:\a\iso", "iso", false),
    ] {
        assert_eq!(
            matcher.should_exclude_dir(Path::new(path), name, false, false),
            expected,
            "dir {name}"
        );
    }

    // Glob matches anywhere in ancestor path, trailing slash / /** globs, and case-insensitive ext.
    for (path, name, ext, size, hidden, system, expected) in [
        (
            r"C:\work\node_modules\pkg\index.js",
            "index.js",
            "js",
            10,
            false,
            false,
            true,
        ),
        (
            r"C:\work\scratch.tmp",
            "scratch.tmp",
            "tmp",
            10,
            false,
            false,
            true,
        ),
        (
            r"C:\repo\build\output\a.js",
            "a.js",
            "js",
            10,
            false,
            false,
            true,
        ),
        (
            r"C:\repo\build\output\sub\a.js",
            "a.js",
            "js",
            10,
            false,
            false,
            true,
        ),
        (
            r"C:\repo\build\output_other\a.js",
            "a.js",
            "js",
            10,
            false,
            false,
            false,
        ),
        (r"C:\a\disk.iso", "disk.iso", "iso", 10, false, false, true),
        (r"C:\a\disk.ISO", "disk.ISO", ".ISO", 10, false, false, true),
        // Hidden, system, and max file size checks.
        (r"C:\a\h.txt", "h.txt", "txt", 1, true, false, true),
        (r"C:\a\s.txt", "s.txt", "txt", 1, false, true, true),
        (r"C:\a\ok.txt", "ok.txt", "txt", 100, false, false, false),
        (r"C:\a\big.txt", "big.txt", "txt", 101, false, false, true),
    ] {
        assert_eq!(
            matcher.should_exclude_file(Path::new(path), name, ext, size, hidden, system),
            expected,
            "file {path}"
        );
    }

    // Trailing slash and explicit /** path globs also match nested descendants cleanly.
    let slash_matcher = ExclusionMatcher::compile(&ExclusionConfig {
        rules: vec![
            rule(
                "g_slash",
                ExclusionRuleKind::GlobPattern,
                "build/out/",
                true,
            ),
            rule(
                "g_star",
                ExclusionRuleKind::GlobPattern,
                "docs/gen/**",
                true,
            ),
        ],
        ..cfg_default()
    })
    .unwrap();
    for (path, name, ext) in [
        (r"C:\repo\build\out\deep\file.js", "file.js", "js"),
        (r"C:\repo\docs\gen\api\index.html", "index.html", "html"),
    ] {
        assert!(slash_matcher.should_exclude_file(Path::new(path), name, ext, 10, false, false));
    }

    // Invalid glob returns an error.
    let bad = ExclusionConfig {
        rules: vec![rule(
            "bad",
            ExclusionRuleKind::GlobPattern,
            "[unclosed",
            true,
        )],
        ..cfg_default()
    };
    assert!(ExclusionMatcher::compile(&bad).is_err());
}

#[test]
fn rule_diff_distinguishes_add_dir_remove_and_full_rescan() {
    let base = ExclusionConfig {
        rules: vec![
            rule("d1", ExclusionRuleKind::Directory, r"C:\Secret", true),
            rule("g1", ExclusionRuleKind::GlobPattern, "*.log", true),
        ],
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: Some(1_000),
    };

    // Add-only requires prune only, no rescan.
    let mut added = base.clone();
    added
        .rules
        .push(rule("e1", ExclusionRuleKind::Extension, "bak", true));
    let d_add = base.diff(&added);
    assert!(d_add.has_additions);
    assert!(!d_add.has_removals);
    assert!(!d_add.needs_full_rescan);
    assert!(d_add.removed_dirs.is_empty());

    // Removing only a Directory rule targets that directory without full rescan.
    let mut rm_dir = base.clone();
    rm_dir.rules[0].enabled = false;
    let d_dir = base.diff(&rm_dir);
    assert!(!d_dir.has_additions);
    assert!(d_dir.has_removals);
    assert!(!d_dir.needs_full_rescan);
    assert_eq!(d_dir.removed_dirs, vec![PathBuf::from(r"C:\Secret")]);

    // Removing a glob rule requires full rescan.
    let mut rm_glob = base.clone();
    rm_glob.rules[1].enabled = false;
    assert!(base.diff(&rm_glob).has_removals && base.diff(&rm_glob).needs_full_rescan);

    // Relaxing hidden flag or max_file_size_bytes requires full rescan.
    let mut relax_hidden = base.clone();
    relax_hidden.exclude_hidden = false;
    assert!(base.diff(&relax_hidden).needs_full_rescan);

    for new_size in [Some(2_000), None, Some(500)] {
        let mut relaxed = base.clone();
        relaxed.max_file_size_bytes = new_size;
        assert_eq!(
            base.diff(&relaxed).needs_full_rescan,
            new_size != Some(500),
            "max_file_size_bytes {new_size:?} diff"
        );
        assert_eq!(base.diff(&relaxed).has_additions, new_size == Some(500));
    }
}

#[test]
fn should_exclude_root_dir_allows_hidden_system_root_but_enforces_rules_and_children() {
    let cfg = ExclusionConfig {
        exclude_hidden: true,
        exclude_system: true,
        ..cfg_default()
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();

    // Explicit root ignores hidden/system flags (NTFS volume root D:\ has both).
    assert!(!matcher.should_exclude_root_dir(Path::new(r"D:\"), r"D:\"));
    assert!(matcher.should_exclude_dir(Path::new(r"D:\"), r"D:\", true, true));

    // Hidden or system child dirs inside D:\ remain excluded.
    assert!(matcher.should_exclude_dir(Path::new(r"D:\.hidden"), ".hidden", true, false));
    assert!(matcher.should_exclude_dir(
        Path::new(r"D:\System Volume Information"),
        "System Volume Information",
        false,
        true
    ));
    assert!(!matcher.should_exclude_dir(Path::new(r"D:\Work"), "Work", false, false));

    // In-memory prune keeps NO_PARENT root while pruning hidden/system children.
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\", true, true);
    insert_files(
        &mut store,
        root,
        &[("top.txt", "txt", FileCategory::Document, 10, 1)],
    );
    let sys_child = store.insert_dir(root, "SysDir", false, true);
    insert_files(
        &mut store,
        sys_child,
        &[("sys.dat", "dat", FileCategory::Other, 10, 1)],
    );
    let hidden_child = store.insert_dir(root, "HiddenDir", true, false);
    insert_files(
        &mut store,
        hidden_child,
        &[("secret.txt", "txt", FileCategory::Document, 10, 1)],
    );
    assert_eq!(store.prune(&matcher), 2);
    assert_eq!(store.dir_count(), 1);
    assert_eq!(store.len(), 1);

    // Explicit Directory rule matching the root still excludes it.
    let explicit_matcher = ExclusionMatcher::compile(&ExclusionConfig {
        rules: vec![rule("d_root", ExclusionRuleKind::Directory, r"D:\", true)],
        ..cfg
    })
    .unwrap();
    assert!(explicit_matcher.should_exclude_root_dir(Path::new(r"D:\"), r"D:\"));
    assert_eq!(store.prune(&explicit_matcher), 1);
    assert_eq!(store.dir_count(), 0);
    assert_eq!(store.len(), 0);
}

#[test]
fn explicit_roots_override_only_developer_presets() {
    let mut cfg = ExclusionConfig::default();
    let root = Path::new("D:/work/node_modules/tool");
    assert!(cfg.blocking_root_rule(root).unwrap().is_none());
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    assert!(!matcher.should_exclude_child_dir(&root.join("src"), "src", false, false));
    assert!(matcher.should_exclude_child_dir(&root.join(".git"), ".git", false, false));
    assert!(!matcher.should_exclude_file(
        Path::new("D:/work/node_modules"),
        "node_modules",
        "",
        0,
        false,
        false
    ));
    assert!(!matcher.should_exclude_dir(Path::new("D:/work/data.tmp"), "data.tmp", false, false));
    assert!(
        cfg.blocking_root_rule(Path::new("D:/$RECYCLE.BIN/sub"))
            .unwrap()
            .is_some()
    );
    cfg.rules.push(rule(
        "user",
        ExclusionRuleKind::GlobPattern,
        "node_modules",
        true,
    ));
    assert_eq!(cfg.blocking_root_rule(root).unwrap().unwrap().id, "user");
}

#[test]
fn system_cache_presets_prune_children_but_allow_explicit_roots() {
    let cfg = ExclusionConfig::default();
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    for suffix in [
        "AppData/LocalLow",
        "AppData/Local/CrashDumps",
        "AppData/Local/D3DSCache",
        "AppData/Local/Google/Chrome/User Data",
        "AppData/Local/Microsoft/Edge/User Data",
        "AppData/Local/NVIDIA",
    ] {
        let path = Path::new("D:/Users/tester").join(suffix);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            matcher.should_exclude_child_dir(&path, name, false, false),
            "{suffix}"
        );
        assert!(!matcher.should_exclude_root_dir(&path, name), "{suffix}");
        assert!(
            cfg.blocking_root_rule(&path.join("nested"))
                .unwrap()
                .is_none(),
            "{suffix}"
        );
    }
    for suffix in ["AppData/Local/Programs", "AppData/Roaming"] {
        let path = Path::new("D:/Users/tester").join(suffix);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            !matcher.should_exclude_child_dir(&path, name, false, false),
            "{suffix}"
        );
    }
}

#[test]
fn typed_extensions_and_segment_globs_preserve_legacy_rules() {
    let cfg = ExclusionConfig {
        rules: vec![
            rule("log", ExclusionRuleKind::Extension, "*.LOG", true),
            rule(
                "custom.v2.1.0",
                ExclusionRuleKind::GlobPattern,
                "work/*/out/",
                true,
            ),
        ],
        ..Default::default()
    };
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    let excludes =
        |path: &str| matcher.should_exclude_file(Path::new(path), "item", "", 1, false, false);
    assert!(matcher.should_exclude_file(Path::new("D:/a.log"), "a.log", "log", 1, false, false));
    assert!(excludes("D:/work/a/out/file"));
    assert!(!excludes("D:/work/a/out"));
    assert!(!excludes("D:/work/a/b/out/file"));
    let mut old = cfg.clone();
    old.rules[1].id = "custom.123.0".into();
    assert!(
        ExclusionMatcher::compile(&old)
            .unwrap()
            .should_exclude_file(
                Path::new("D:/work/a/b/out/file"),
                "file",
                "",
                1,
                false,
                false
            )
    );
    assert!(old.diff(&cfg).needs_full_rescan);
}
