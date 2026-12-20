//! Compact in-memory file index, exclusion matcher, and pinyin/fuzzy ranking engine.

pub mod arena;
pub mod client;
pub mod engine;
pub mod exclusion;
pub mod ipc_conv;
pub mod search;
pub mod snapshot;
pub mod usn_store;

pub use arena::{
    CategoryCounts, DirNode, FLAG_HAS_CJK, FLAG_HIDDEN, FLAG_IS_DIR, FLAG_SYSTEM, FileNode,
    IndexMode, IndexStats, IndexStore, NO_PARENT, has_cjk,
};
pub use client::HybridIndexEngine;
pub use nianlai_ipc::{DEFAULT_PIPE_NAME, VolumeBackendStatusDto};
pub use engine::{FallbackIndexEngine, SnapshotCallback, StatusCallback, sync_scan_into_store};
pub use exclusion::{
    ExclusionConfig, ExclusionMatcher, ExclusionRule, ExclusionRuleKind, RuleDiff,
    preset_rule_packs,
};
pub use ipc_conv::{
    category_counts_from_dto, category_counts_to_dto, exclusion_config_from_dto,
    exclusion_config_to_dto, exclusion_rule_from_dto, exclusion_rule_kind_from_dto,
    exclusion_rule_kind_to_dto, exclusion_rule_to_dto, index_mode_from_dto, index_mode_to_dto,
    rule_diff_from_dto, rule_diff_to_dto,
};
pub use search::SearchEngine;
pub use snapshot::{MAX_SNAPSHOT_BYTES, SnapshotLoadStatus, exclusion_config_hash};
pub use usn_store::UsnVolumeIndex;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    use nianlai_ext_sdk::{FileCategory, FileEntry};
    use tempfile::TempDir;

    use super::*;

    fn rule(id: &str, kind: ExclusionRuleKind, pattern: &str, enabled: bool) -> ExclusionRule {
        ExclusionRule {
            id: id.into(),
            kind,
            pattern: pattern.into(),
            enabled,
            source_pack: None,
        }
    }

    fn make_entry(path: &str, name: &str, parent_dir: &str, ext: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            id: 0,
            name: name.into(),
            path: path.into(),
            parent_dir: parent_dir.into(),
            extension: ext.into(),
            category: FileCategory::from_extension(ext, is_dir),
            size_bytes: 1024,
            modified_ts: 1_700_000_000,
            is_dir,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn preset_packs_compile_and_contain_expected_entries() {
        let packs = preset_rule_packs();
        assert_eq!(packs.len(), 14);
        let cfg = ExclusionConfig {
            rules: packs,
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
        };
        let matcher = ExclusionMatcher::compile(&cfg).unwrap();

        assert!(matcher.should_exclude_dir(Path::new(r"C:\proj\node_modules"), "node_modules", false, false));
        assert!(matcher.should_exclude_dir(Path::new(r"C:\proj\.git"), ".git", false, false));
        assert!(matcher.should_exclude_dir(Path::new(r"C:\proj\target"), "target", false, false));
        assert!(matcher.should_exclude_dir(Path::new(r"C:\proj\__pycache__"), "__pycache__", false, false));
        assert!(matcher.should_exclude_dir(Path::new(r"C:\$RECYCLE.BIN"), "$RECYCLE.BIN", false, false));
        assert!(matcher.should_exclude_dir(
            Path::new(r"C:\System Volume Information"),
            "System Volume Information",
            false,
            false
        ));

        assert!(matcher.should_exclude_file(Path::new(r"C:\a\foo.tmp"), "foo.tmp", "tmp", 10, false, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\~$doc.docx"), "~$doc.docx", "docx", 10, false, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\bar.cache"), "bar.cache", "cache", 10, false, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\Thumbs.db"), "Thumbs.db", "db", 10, false, false));
        assert!(!matcher.should_exclude_file(Path::new(r"C:\a\report.docx"), "report.docx", "docx", 10, false, false));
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
        assert!(matcher.should_exclude_dir(Path::new(r"C:\temp"), "temp", false, false));
        assert!(matcher.should_exclude_dir(Path::new(r"c:/TEMP/sub"), "sub", false, false));
        assert!(!matcher.should_exclude_dir(Path::new(r"C:\Template"), "Template", false, false));
        assert!(!matcher.should_exclude_dir(Path::new(r"C:\Disabled"), "Disabled", false, false));

        // Glob matches anywhere in ancestor path.
        assert!(matcher.should_exclude_file(
            Path::new(r"C:\work\node_modules\pkg\index.js"),
            "index.js",
            "js",
            10,
            false,
            false
        ));
        assert!(matcher.should_exclude_file(
            Path::new(r"C:\work\scratch.tmp"),
            "scratch.tmp",
            "tmp",
            10,
            false,
            false
        ));
        assert!(matcher.should_exclude_dir(
            Path::new(r"C:\repo\build\output"),
            "output",
            false,
            false
        ));
        assert!(matcher.should_exclude_file(
            Path::new(r"C:\repo\build\output\a.js"),
            "a.js",
            "js",
            10,
            false,
            false
        ));
        assert!(matcher.should_exclude_file(
            Path::new(r"C:\repo\build\output\sub\a.js"),
            "a.js",
            "js",
            10,
            false,
            false
        ));
        assert!(!matcher.should_exclude_file(
            Path::new(r"C:\repo\build\output_other\a.js"),
            "a.js",
            "js",
            10,
            false,
            false
        ));

        // Trailing slash and explicit /** path globs also match nested descendants cleanly.
        let slash_cfg = ExclusionConfig {
            rules: vec![
                rule("g_slash", ExclusionRuleKind::GlobPattern, "build/out/", true),
                rule("g_star", ExclusionRuleKind::GlobPattern, "docs/gen/**", true),
            ],
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let slash_matcher = ExclusionMatcher::compile(&slash_cfg).unwrap();
        assert!(slash_matcher.should_exclude_file(
            Path::new(r"C:\repo\build\out\deep\file.js"),
            "file.js",
            "js",
            10,
            false,
            false
        ));
        assert!(slash_matcher.should_exclude_file(
            Path::new(r"C:\repo\docs\gen\api\index.html"),
            "index.html",
            "html",
            10,
            false,
            false
        ));

        // Extensions are case-insensitive and apply only to files.
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\disk.iso"), "disk.iso", "iso", 10, false, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\disk.ISO"), "disk.ISO", ".ISO", 10, false, false));
        assert!(!matcher.should_exclude_dir(Path::new(r"C:\a\iso"), "iso", false, false));

        // Hidden, system, and max file size checks.
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\h.txt"), "h.txt", "txt", 1, true, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\s.txt"), "s.txt", "txt", 1, false, true));
        assert!(!matcher.should_exclude_file(Path::new(r"C:\a\ok.txt"), "ok.txt", "txt", 100, false, false));
        assert!(matcher.should_exclude_file(Path::new(r"C:\a\big.txt"), "big.txt", "txt", 101, false, false));

        // Invalid glob returns an error.
        let bad = ExclusionConfig {
            rules: vec![rule("bad", ExclusionRuleKind::GlobPattern, "[unclosed", true)],
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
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
        let d_glob = base.diff(&rm_glob);
        assert!(d_glob.has_removals);
        assert!(d_glob.needs_full_rescan);

        // Relaxing hidden flag or max_file_size_bytes requires full rescan.
        let mut relax_hidden = base.clone();
        relax_hidden.exclude_hidden = false;
        assert!(base.diff(&relax_hidden).needs_full_rescan);

        let mut relax_size = base.clone();
        relax_size.max_file_size_bytes = Some(2_000);
        assert!(base.diff(&relax_size).needs_full_rescan);

        let mut drop_size = base.clone();
        drop_size.max_file_size_bytes = None;
        assert!(base.diff(&drop_size).needs_full_rescan);

        // Tightening size limit is addition-only.
        let mut tighten_size = base.clone();
        tighten_size.max_file_size_bytes = Some(500);
        let d_tight = base.diff(&tighten_size);
        assert!(d_tight.has_additions);
        assert!(!d_tight.needs_full_rescan);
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
    fn search_engine_supports_pinyin_polyphones_mixed_ranking_counts_mru_and_cancel() {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        store.insert_file(root, "季度报告_2026Q4.docx", "docx", FileCategory::Document, 100, 1, false, false);
        store.insert_file(root, "银行对账单.xlsx", "xlsx", FileCategory::Document, 100, 1, false, false);
        store.insert_file(root, "行业分析.pdf", "pdf", FileCategory::Document, 100, 1, false, false);
        store.insert_file(root, "微信Weixin.exe", "exe", FileCategory::App, 100, 1, false, false);
        store.insert_file(root, "alpha", "", FileCategory::Other, 10, 1, false, false);
        store.insert_file(root, "alpha_beta.txt", "txt", FileCategory::Document, 10, 1, false, false);
        store.insert_file(root, "my_alpha_notes.md", "md", FileCategory::Document, 10, 1, false, false);
        store.insert_file(root, "a_l_p_h_a_fuzzy.rs", "rs", FileCategory::Code, 10, 1, false, false);
        store.insert_file(root, "report.png", "png", FileCategory::Image, 10, 1, false, false);
        store.insert_file(root, "report.rs", "rs", FileCategory::Code, 10, 1, false, false);
        store.insert_file(root, "report.docx", "docx", FileCategory::Document, 10, 1, false, false);

        let engine = SearchEngine::new();
        let cancel = AtomicU64::new(1);
        let empty_mru = HashMap::new();

        // Full pinyin.
        let (items, _) = engine
            .search(&store, "jidubaogao", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert!(items.iter().any(|it| it.title == "季度报告_2026Q4.docx"));

        // Pinyin initials.
        let (items, _) = engine
            .search(&store, "jdbg", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert!(items.iter().any(|it| it.title == "季度报告_2026Q4.docx"));

        // Polyphone: 银行 (yinhang) vs 行业 (hangye).
        let (yh, _) = engine
            .search(&store, "yinhang", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert!(yh.iter().any(|it| it.title == "银行对账单.xlsx"));

        let (hy, _) = engine
            .search(&store, "hang", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        let hy_titles: Vec<&str> = hy.iter().map(|i| i.title.as_str()).collect();
        assert!(hy_titles.contains(&"银行对账单.xlsx"));
        assert!(hy_titles.contains(&"行业分析.pdf"));

        // Mixed CJK / ASCII.
        let (wx, _) = engine
            .search(&store, "weixin", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert!(wx.iter().any(|it| it.title == "微信Weixin.exe"));

        // Ranking order: exact > prefix > substring > fuzzy.
        let (ranked, _) = engine
            .search(&store, "alpha", FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        let titles: Vec<&str> = ranked.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "alpha",
                "alpha_beta.txt",
                "my_alpha_notes.md",
                "a_l_p_h_a_fuzzy.rs"
            ]
        );

        // CategoryCounts reflects all matches BEFORE filtering by selected category.
        let (code_only, counts) = engine
            .search(&store, "report", FileCategory::Code, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert_eq!(code_only.len(), 1);
        assert_eq!(code_only[0].title, "report.rs");
        assert_eq!(counts.all, 3);
        assert_eq!(counts.image, 1);
        assert_eq!(counts.code, 1);
        assert_eq!(counts.document, 1);

        // MRU boost promotes boosted entry to the top.
        let mut mru = HashMap::new();
        let boosted_path = format!(r"D:\Work{}report.png", std::path::MAIN_SEPARATOR);
        mru.insert(boosted_path, 5_000);
        let (boosted, _) = engine
            .search(&store, "report", FileCategory::All, 20, &mru, &cancel, 1)
            .unwrap();
        assert_eq!(boosted[0].title, "report.png");

        // Empty query returns apps deduplicated against indexed files.
        let app_path = format!(r"D:\Work{}微信Weixin.exe", std::path::MAIN_SEPARATOR);
        store.replace_apps(vec![
            make_entry(&app_path, "微信Weixin.exe", r"D:\Work", "exe", false),
            make_entry(&app_path, "微信Weixin.exe", r"D:\Work", "exe", false),
        ]);
        let (empty_items, empty_counts) = engine
            .search(&store, "", FileCategory::All, 20, &mru, &cancel, 1)
            .unwrap();
        assert_eq!(empty_counts.app, 1);
        assert_eq!(empty_counts.image, 1);
        assert_eq!(empty_items.len(), 2);

        // Superseded query generation returns None immediately.
        assert!(
            engine
                .search(&store, "report", FileCategory::All, 20, &empty_mru, &cancel, 999)
                .is_none()
        );
    }

    #[test]
    fn sync_scan_prunes_node_modules_and_apply_exclusion_prunes_in_memory() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
        fs::write(root.join("src/keep.log"), b"log").unwrap();
        fs::write(root.join("node_modules/pkg/ignored.js"), b"module.exports = {}").unwrap();

        let base_cfg = ExclusionConfig {
            rules: preset_rule_packs(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let matcher = ExclusionMatcher::compile(&base_cfg).unwrap();
        let mut store = IndexStore::new();
        sync_scan_into_store(&[root.to_path_buf()], &matcher, &mut store);

        let search = SearchEngine::new();
        let cancel = AtomicU64::new(1);
        let mru = HashMap::new();
        let (js_hits, _) = search
            .search(&store, "ignored", FileCategory::All, 20, &mru, &cancel, 1)
            .unwrap();
        assert!(js_hits.is_empty(), "node_modules subtree must be pruned");

        let (rs_hits, _) = search
            .search(&store, "main", FileCategory::All, 20, &mru, &cancel, 1)
            .unwrap();
        assert_eq!(rs_hits.len(), 1);

        // Verify FallbackIndexEngine::apply_exclusion_config prunes immediately without rescan.
        let engine = FallbackIndexEngine::new(base_cfg.clone()).unwrap();
        engine.start_full_scan(vec![root.to_path_buf()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let stats = engine.stats();
            if !stats.is_scanning && stats.file_count > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let gen1 = engine.next_query_gen();
        let (before, _) = engine
            .search("keep.log", FileCategory::All, 20, &mru, gen1)
            .unwrap();
        assert_eq!(before.len(), 1);

        let mut tighter = base_cfg;
        tighter
            .rules
            .push(rule("no_log", ExclusionRuleKind::Extension, "log", true));
        let diff = engine.apply_exclusion_config(tighter).unwrap();
        assert!(diff.has_additions);
        assert!(!diff.needs_full_rescan);
        assert_eq!(diff.newly_excluded_count, 1);

        let gen2 = engine.next_query_gen();
        let (after, _) = engine
            .search("keep.log", FileCategory::All, 20, &mru, gen2)
            .unwrap();
        assert!(after.is_empty());

        // Removing a Directory rule triggers targeted rescan without full rebuild.
        let secret_dir = root.join("secret_dir");
        fs::create_dir_all(&secret_dir).unwrap();
        fs::write(secret_dir.join("revealed.txt"), b"ok").unwrap();
        let mut with_dir_excl = ExclusionConfig {
            rules: preset_rule_packs(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        with_dir_excl
            .rules
            .push(rule("no_log", ExclusionRuleKind::Extension, "log", true));
        with_dir_excl.rules.push(rule(
            "secret",
            ExclusionRuleKind::Directory,
            &secret_dir.to_string_lossy(),
            true,
        ));
        engine.apply_exclusion_config(with_dir_excl.clone()).unwrap();
        let gen3 = engine.next_query_gen();
        assert!(
            engine
                .search("revealed.txt", FileCategory::All, 20, &mru, gen3)
                .unwrap()
                .0
                .is_empty()
        );

        let mut removed_dir_cfg = with_dir_excl;
        removed_dir_cfg.rules.retain(|r| r.id != "secret");
        let rm_diff = engine.apply_exclusion_config(removed_dir_cfg).unwrap();
        assert!(!rm_diff.needs_full_rescan);
        assert_eq!(rm_diff.removed_dirs, vec![secret_dir]);
        let deadline2 = Instant::now() + Duration::from_secs(5);
        let mut found = false;
        while Instant::now() < deadline2 {
            let g = engine.next_query_gen();
            if let Some((hits, _)) = engine.search("revealed.txt", FileCategory::All, 20, &mru, g)
                && hits.iter().any(|h| h.title == "revealed.txt")
            {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(found, "targeted rescan must index newly unexcluded directory");

        engine.stop();
    }

    #[test]
    fn arena_revives_dead_ancestors_in_ensure_dir_chain() {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, r"C:\", false, false);
        let parent = store.insert_dir(root, "Parent", false, false);
        let child = store.insert_dir(parent, "Child", false, false);
        store.insert_file(child, "old.txt", "txt", FileCategory::Document, 10, 1, false, false);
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
    fn overlapping_roots_yield_no_duplicate_counts() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("top.txt"), b"top").unwrap();
        fs::write(sub.join("nested.txt"), b"nested").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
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
    fn should_exclude_root_dir_allows_hidden_system_root_but_enforces_rules_and_children() {
        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: true,
            exclude_system: true,
            max_file_size_bytes: None,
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
        store.insert_file(root, "top.txt", "txt", FileCategory::Document, 10, 1, false, false);
        let sys_child = store.insert_dir(root, "SysDir", false, true);
        store.insert_file(
            sys_child,
            "sys.dat",
            "dat",
            FileCategory::Other,
            10,
            1,
            false,
            false,
        );
        let hidden_child = store.insert_dir(root, "HiddenDir", true, false);
        store.insert_file(
            hidden_child,
            "secret.txt",
            "txt",
            FileCategory::Document,
            10,
            1,
            false,
            false,
        );
        assert_eq!(store.prune(&matcher), 2);
        assert_eq!(store.dir_count(), 1);
        assert_eq!(store.len(), 1);

        // Explicit Directory rule matching the root still excludes it.
        let explicit_root_cfg = ExclusionConfig {
            rules: vec![rule("d_root", ExclusionRuleKind::Directory, r"D:\", true)],
            exclude_hidden: true,
            exclude_system: true,
            max_file_size_bytes: None,
        };
        let explicit_matcher = ExclusionMatcher::compile(&explicit_root_cfg).unwrap();
        assert!(explicit_matcher.should_exclude_root_dir(Path::new(r"D:\"), r"D:\"));
        assert_eq!(store.prune(&explicit_matcher), 1);
        assert_eq!(store.dir_count(), 0);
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
            assert_eq!(chain_store.materialize_path(work_id, "b.txt"), r"D:\Work\b.txt");
            assert!(!chain_store.materialize_path(work_id, "b.txt").contains(r"\\"));
            assert_ne!(chain_store.materialize_dir(root_id), "D:");

            // Upserting a root-level file with empty parent_dir keeps D:\ intact.
            let root_file = make_entry(r"D:\a.txt", "a.txt", "", "txt", false);
            chain_store.upsert_entry(&root_file);
            assert_eq!(chain_store.materialize_entry(0).parent_dir, r"D:\");
            assert_eq!(chain_store.materialize_entry(0).path, r"D:\a.txt");
        }
    }

    #[test]
    fn status_callback_fires_on_pause_apps_and_full_scan_completion() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("hello.txt"), b"hello").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let engine = Arc::new(FallbackIndexEngine::new(cfg.clone()).unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        let engine_cb = Arc::clone(&engine);
        engine.set_status_callback(Arc::new(move || {
            // Calling stats() inside callback confirms no store/watcher lock is held.
            let _ = engine_cb.stats();
            hits_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }));

        // set_paused fires only on actual state transitions.
        engine.set_paused(true);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 1);
        engine.set_paused(true);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 1);
        engine.set_paused(false);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 2);

        // set_apps fires immediately.
        engine.set_apps(vec![make_entry(r"D:\Apps\demo.exe", "demo.exe", r"D:\Apps", "exe", false)]);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), 3);

        // start_full_scan fires on start (0 -> 1) and completion (1 -> 0 / merged).
        engine.start_full_scan(vec![root.to_path_buf()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let stats = engine.stats();
            if !stats.is_scanning
                && stats.file_count > 0
                && hits.load(std::sync::atomic::Ordering::Acquire) >= 5
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let stats = engine.stats();
        assert!(!stats.is_scanning);
        assert!(stats.file_count > 0);
        assert!(
            hits.load(std::sync::atomic::Ordering::Acquire) >= 5,
            "expected >= 5 callbacks (pause, resume, set_apps, scan start, scan complete), got {}",
            hits.load(std::sync::atomic::Ordering::Acquire)
        );

        // apply_exclusion_config pruning fires when entries are actually removed.
        let before_prune = hits.load(std::sync::atomic::Ordering::Acquire);
        let mut tighter = cfg;
        tighter
            .rules
            .push(rule("no_txt", ExclusionRuleKind::Extension, "txt", true));
        let diff = engine.apply_exclusion_config(tighter).unwrap();
        assert_eq!(diff.newly_excluded_count, 1);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Acquire), before_prune + 1);

        engine.stop();
    }

    #[test]
    fn ipc_conv_round_trips_all_types() {
        for mode in [
            IndexMode::ServiceConnected,
            IndexMode::FallbackDirIndex,
            IndexMode::Paused,
        ] {
            let dto = index_mode_to_dto(mode);
            assert_eq!(index_mode_from_dto(dto), mode);
            let dto_via_into: nianlai_ipc::IndexModeDto = mode.into();
            assert_eq!(dto_via_into, dto);
            assert_eq!(IndexMode::from(dto_via_into), mode);
        }

        let counts = CategoryCounts {
            all: 42,
            app: 3,
            document: 10,
            image: 5,
            video: 2,
            audio: 4,
            code: 8,
            archive: 1,
            folder: 6,
            other: 3,
        };
        let counts_dto = category_counts_to_dto(counts);
        assert_eq!(category_counts_from_dto(counts_dto.clone()), counts);
        assert_eq!(CategoryCounts::from(nianlai_ipc::CategoryCountsDto::from(counts)), counts);
        assert_eq!(counts_dto.code, 8);

        for kind in [
            ExclusionRuleKind::Directory,
            ExclusionRuleKind::GlobPattern,
            ExclusionRuleKind::Extension,
        ] {
            let dto = exclusion_rule_kind_to_dto(kind);
            assert_eq!(exclusion_rule_kind_from_dto(dto), kind);
            assert_eq!(
                ExclusionRuleKind::from(nianlai_ipc::ExclusionRuleKindDto::from(kind)),
                kind
            );
        }

        let rules = vec![
            ExclusionRule {
                id: "r1".into(),
                kind: ExclusionRuleKind::Directory,
                pattern: r"D:\Secret".into(),
                enabled: true,
                source_pack: None,
            },
            ExclusionRule {
                id: "r2".into(),
                kind: ExclusionRuleKind::GlobPattern,
                pattern: "node_modules".into(),
                enabled: true,
                source_pack: Some("开发目录".into()),
            },
            ExclusionRule {
                id: "r3".into(),
                kind: ExclusionRuleKind::Extension,
                pattern: ".iso".into(),
                enabled: false,
                source_pack: None,
            },
        ];
        for r in &rules {
            let r_dto = exclusion_rule_to_dto(r);
            assert_eq!(&exclusion_rule_from_dto(r_dto), r);
            assert_eq!(
                &ExclusionRule::from(nianlai_ipc::ExclusionRuleDto::from(r.clone())),
                r
            );
        }

        let cfg = ExclusionConfig {
            rules,
            exclude_hidden: true,
            exclude_system: false,
            max_file_size_bytes: Some(1024 * 1024),
        };
        let cfg_dto = exclusion_config_to_dto(&cfg);
        assert_eq!(exclusion_config_from_dto(cfg_dto), cfg);
        assert_eq!(
            ExclusionConfig::from(nianlai_ipc::ExclusionConfigDto::from(cfg.clone())),
            cfg
        );

        let diff = RuleDiff {
            newly_excluded_count: 17,
            removed_dirs: vec![PathBuf::from(r"D:\Old"), PathBuf::from(r"E:\Cache")],
            needs_full_rescan: true,
            has_additions: true,
            has_removals: true,
        };
        let diff_dto = rule_diff_to_dto(&diff);
        assert_eq!(rule_diff_from_dto(diff_dto), diff);
        assert_eq!(RuleDiff::from(nianlai_ipc::RuleDiffDto::from(diff.clone())), diff);
    }

    #[test]
    fn usn_store_resolves_chains_filters_roots_guards_cycles_and_applies_events() {
        use nianlai_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};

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
                UsnVolumeEntry {
                    frn: 11,
                    parent_frn: root_frn_with_seq,
                    name: "Work2".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 12,
                    parent_frn: 11,
                    name: "sibling.txt".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                // Allowed nested directory and file.
                UsnVolumeEntry {
                    frn: 20,
                    parent_frn: 10,
                    name: "docs".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 21,
                    parent_frn: 20,
                    name: "notes.md".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                // Excluded by glob pattern (node_modules) including child.
                UsnVolumeEntry {
                    frn: 30,
                    parent_frn: 10,
                    name: "node_modules".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 31,
                    parent_frn: 30,
                    name: "index.js".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                // Excluded by hidden flag on non-root directory (and its file child).
                UsnVolumeEntry {
                    frn: 40,
                    parent_frn: 10,
                    name: "hidden_sub".into(),
                    is_dir: true,
                    is_hidden: true,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 41,
                    parent_frn: 40,
                    name: "secret.txt".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                // Cycle: 50 -> 51 -> 50 (must terminate safely and be skipped).
                UsnVolumeEntry {
                    frn: 50,
                    parent_frn: 51,
                    name: "loop_a".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 51,
                    parent_frn: 50,
                    name: "loop_b".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
            ],
        };

        let cfg = ExclusionConfig {
            rules: vec![rule("g1", ExclusionRuleKind::GlobPattern, "node_modules", true)],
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
                UsnRecordEvent::Create(UsnVolumeEntry {
                    frn: 60,
                    parent_frn: 20,
                    name: "created.rs".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                }),
                UsnRecordEvent::Create(UsnVolumeEntry {
                    frn: 61,
                    parent_frn: 11,
                    name: "outside.rs".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                }),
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

        assert!(usn.apply_events(
            &[UsnRecordEvent::Delete { frn: 21 }],
            &matcher,
            &mut store,
        ));
        assert!(titles_for(&store, "notes.md").is_empty());
    }

    #[test]
    fn search_with_scores_returns_descending_scores_matching_items() {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        store.insert_file(root, "alpha", "", FileCategory::Other, 10, 1, false, false);
        store.insert_file(root, "alpha_beta.txt", "txt", FileCategory::Document, 10, 1, false, false);
        store.insert_file(root, "my_alpha_notes.md", "md", FileCategory::Document, 10, 1, false, false);
        store.insert_file(root, "a_l_p_h_a_fuzzy.rs", "rs", FileCategory::Code, 10, 1, false, false);

        let engine = SearchEngine::new();
        let cancel = AtomicU64::new(7);
        let mru = HashMap::new();
        let (scored, counts) = engine
            .search_with_scores(&store, "alpha", FileCategory::All, 20, &mru, &cancel, 7)
            .unwrap();
        assert_eq!(counts.all, 4);
        assert_eq!(scored.len(), 4);

        for (item, score) in &scored {
            assert_eq!(item.score, *score);
        }
        for pair in scored.windows(2) {
            assert!(
                pair[0].1 >= pair[1].1,
                "scores must be descending: {} >= {}",
                pair[0].1,
                pair[1].1
            );
        }

        let (plain, plain_counts) = engine
            .search(&store, "alpha", FileCategory::All, 20, &mru, &cancel, 7)
            .unwrap();
        assert_eq!(plain_counts, counts);
        let scored_ids: Vec<&str> = scored.iter().map(|(it, _)| it.id.as_str()).collect();
        let plain_ids: Vec<&str> = plain.iter().map(|it| it.id.as_str()).collect();
        assert_eq!(scored_ids, plain_ids);
    }

    #[test]
    fn hybrid_engine_without_pipe_runs_fallback_mode_cleanly() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("notes.txt"), b"hello").unwrap();
        fs::write(root.join("scratch.log"), b"log").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let engine = HybridIndexEngine::new(cfg.clone(), None).unwrap();
        assert_eq!(engine.stats().mode, IndexMode::FallbackDirIndex);
        assert!(engine.service_version().is_none());
        assert!(engine.volume_statuses().is_empty());

        engine.set_apps(vec![make_entry(
            r"D:\Apps\DemoApp.exe",
            "DemoApp.exe",
            r"D:\Apps",
            "exe",
            false,
        )]);
        engine.start_full_scan(vec![root.to_path_buf()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let stats = engine.stats();
            if !stats.is_scanning && stats.file_count >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let mru = HashMap::new();
        let g1 = engine.next_query_gen();
        let (hits, _) = engine
            .search("DemoApp", FileCategory::App, 10, &mru, g1)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "DemoApp.exe");

        let mut tighter = cfg;
        tighter
            .rules
            .push(rule("no_log", ExclusionRuleKind::Extension, "log", true));
        let diff = engine.apply_exclusion_config(tighter).unwrap();
        assert!(diff.has_additions);
        assert_eq!(diff.newly_excluded_count, 1);

        let g2 = engine.next_query_gen();
        let (log_hits, _) = engine
            .search("scratch.log", FileCategory::All, 10, &mru, g2)
            .unwrap();
        assert!(log_hits.is_empty());

        engine.set_paused(true);
        assert!(engine.is_paused());
        assert_eq!(engine.stats().mode, IndexMode::Paused);
        engine.set_paused(false);
        assert!(!engine.is_paused());
        assert_eq!(engine.stats().mode, IndexMode::FallbackDirIndex);

        engine.stop();
    }

    #[test]
    fn usn_explicit_non_drive_root_survives_prune_and_dir_delete_cleans_children() {
        use nianlai_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};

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
                UsnVolumeEntry {
                    frn: 110,
                    parent_frn: 100,
                    name: "project".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 111,
                    parent_frn: 110,
                    name: "nested".into(),
                    is_dir: true,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 112,
                    parent_frn: 111,
                    name: "deep.rs".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 113,
                    parent_frn: 110,
                    name: "top.txt".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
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
        assert_eq!(store.prune(&matcher), 0, "explicit non-drive root D:\\Work must survive prune");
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
        use nianlai_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};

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
            UsnVolumeEntry {
                frn: 20,
                parent_frn: 10,
                name: "src".into(),
                is_dir: true,
                is_hidden: false,
                is_system: false,
            },
            UsnVolumeEntry {
                frn: 21,
                parent_frn: 20,
                name: "main.rs".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            },
            // Excluded node_modules directory with 10 files (must NOT be retained).
            UsnVolumeEntry {
                frn: 30,
                parent_frn: 10,
                name: "node_modules".into(),
                is_dir: true,
                is_hidden: false,
                is_system: false,
            },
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
            rules: vec![rule("g_nm", ExclusionRuleKind::GlobPattern, "node_modules", true)],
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
            &[UsnRecordEvent::Create(UsnVolumeEntry {
                frn: 99,
                parent_frn: 30,
                name: "late.js".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            })],
            &matcher,
            &mut store,
        ));
        assert!(!usn.contains_frn(99));
        assert_eq!(store.len(), 3);

        // Verify stop_and_clear_files clears indexed files while preserving apps.
        let engine = FallbackIndexEngine::new(cfg).unwrap();
        engine.set_apps(vec![make_entry(
            r"D:\Apps\KeepMe.exe",
            "KeepMe.exe",
            r"D:\Apps",
            "exe",
            false,
        )]);
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("drop_me.txt"), b"x").unwrap();
        engine.start_full_scan(vec![tmp.path().to_path_buf()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let s = engine.stats();
            if !s.is_scanning && s.file_count > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.stats().file_count > 0);
        engine.stop_and_clear_files();
        let cleared = engine.stats();
        assert_eq!(cleared.file_count, 0);
        assert_eq!(cleared.dir_count, 0);
        assert_eq!(cleared.last_updated_ts, 0);
        let g = engine.next_query_gen();
        let (app_hits, _) = engine
            .search("KeepMe", FileCategory::App, 10, &HashMap::new(), g)
            .unwrap();
        assert_eq!(app_hits.len(), 1);
    }

    #[test]
    fn fallback_pause_and_resume_scans_deferred_roots_and_changes() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let hidden_excl = root.join("excluded_dir");
        fs::create_dir_all(&hidden_excl).unwrap();
        fs::write(root.join("hello.txt"), b"hello").unwrap();
        fs::write(hidden_excl.join("unexcluded.txt"), b"later").unwrap();

        let cfg = ExclusionConfig {
            rules: vec![rule(
                "excl_dir",
                ExclusionRuleKind::Directory,
                &hidden_excl.to_string_lossy(),
                true,
            )],
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let engine = FallbackIndexEngine::new(cfg.clone()).unwrap();
        let mru = HashMap::new();

        // (a) Defer initial scan while paused, then execute automatically on resume.
        engine.set_paused(true);
        engine.start_full_scan(vec![root.to_path_buf()]);
        let s_paused = engine.stats();
        assert_eq!(s_paused.mode, IndexMode::Paused);
        assert_eq!(s_paused.file_count, 0);
        assert!(!s_paused.is_scanning);

        engine.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let s = engine.stats();
            if !s.is_scanning && s.file_count > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let g1 = engine.next_query_gen();
        assert_eq!(
            engine
                .search("hello.txt", FileCategory::All, 10, &mru, g1)
                .unwrap()
                .0
                .len(),
            1
        );

        // (b) Filesystem change while paused is held back until resume.
        engine.set_paused(true);
        fs::write(root.join("added_while_paused.txt"), b"new").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let g2 = engine.next_query_gen();
        assert!(
            engine
                .search("added_while_paused.txt", FileCategory::All, 10, &mru, g2)
                .unwrap()
                .0
                .is_empty(),
            "change made while paused must not be indexed before resume"
        );

        engine.set_paused(false);
        let deadline2 = Instant::now() + Duration::from_secs(5);
        let mut found_added = false;
        while Instant::now() < deadline2 {
            let g = engine.next_query_gen();
            if let Some((hits, _)) =
                engine.search("added_while_paused.txt", FileCategory::All, 10, &mru, g)
                && hits.iter().any(|h| h.title == "added_while_paused.txt")
            {
                found_added = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(found_added, "resuming must catch up on changes made while paused");

        // (c) Relaxing an excluded directory rule while paused rescans on resume.
        engine.set_paused(true);
        let relaxed_cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        engine.apply_exclusion_config(relaxed_cfg).unwrap();
        let g3 = engine.next_query_gen();
        assert!(
            engine
                .search("unexcluded.txt", FileCategory::All, 10, &mru, g3)
                .unwrap()
                .0
                .is_empty()
        );

        engine.set_paused(false);
        let deadline3 = Instant::now() + Duration::from_secs(5);
        let mut found_unexcluded = false;
        while Instant::now() < deadline3 {
            let g = engine.next_query_gen();
            if let Some((hits, _)) =
                engine.search("unexcluded.txt", FileCategory::All, 10, &mru, g)
                && hits.iter().any(|h| h.title == "unexcluded.txt")
            {
                found_unexcluded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(found_unexcluded, "resuming must index directory unexcluded while paused");

        engine.stop();
    }

    #[test]
    fn hybrid_disconnect_while_paused_then_resume_triggers_fallback_scan() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("after_resume.txt"), b"ok").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let engine = HybridIndexEngine::new(cfg, None).unwrap();
        engine.simulate_connected_paused_for_test(vec![root.to_path_buf()]);

        assert!(engine.trigger_disconnect_for_test());
        let after_disc = engine.stats();
        assert_eq!(after_disc.mode, IndexMode::Paused);
        assert_eq!(after_disc.file_count, 0);
        assert!(!after_disc.is_scanning);

        engine.set_paused(false);
        let mru = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = false;
        while Instant::now() < deadline {
            let stats = engine.stats();
            let g = engine.next_query_gen();
            if stats.mode == IndexMode::FallbackDirIndex
                && stats.file_count > 0
                && let Some((hits, _)) =
                    engine.search("after_resume.txt", FileCategory::All, 10, &mru, g)
                && hits.iter().any(|h| h.title == "after_resume.txt")
            {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            found,
            "resuming after disconnecting while paused must scan deferred fallback roots"
        );
        engine.stop();
    }

    #[test]
    #[ignore = "synthetic 100k benchmark; run with cargo test -p nianlai-index --release -- --ignored --nocapture"]
    fn bench_100k_pinyin_search() {
        let build_start = Instant::now();
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, r"D:\Archive", false, false);
        let dirs: Vec<u32> = (0..200)
            .map(|i| store.insert_dir(root, &format!("项目目录_{i:03}"), false, false))
            .collect();

        let prefixes = ["季度报告", "会议纪要", "系统架构", "用户手册", "项目计划", "财务明细", "银行对账", "DesignSpec"];
        let exts = [
            ("docx", FileCategory::Document),
            ("xlsx", FileCategory::Document),
            ("pdf", FileCategory::Document),
            ("rs", FileCategory::Code),
            ("png", FileCategory::Image),
        ];
        for i in 0..100_000usize {
            let dir_id = dirs[i % dirs.len()];
            let p = prefixes[i % prefixes.len()];
            let (ext, cat) = exts[i % exts.len()];
            let name = format!("{p}_2026_{i:06}.{ext}");
            store.insert_file(dir_id, &name, ext, cat, (i as u64) * 16, 1_700_000_000, false, false);
        }
        let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
        let bytes = store.estimated_bytes();

        let engine = SearchEngine::new();
        let cancel = AtomicU64::new(1);
        let mru = HashMap::new();
        for q in ["jidubaogao", "jdbg", "yinhang", "designspec"] {
            let t0 = Instant::now();
            let (hits, counts) = engine
                .search(&store, q, FileCategory::All, 50, &mru, &cancel, 1)
                .unwrap();
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "query={q:?} hits={} total_matches={} latency={ms:.2}ms",
                hits.len(),
                counts.all
            );
        }
        println!(
            "100k index built in {build_ms:.2}ms, arena estimate={} bytes ({:.2} MiB)",
            bytes,
            bytes as f64 / (1024.0 * 1024.0)
        );
    }
}
