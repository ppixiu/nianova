use super::*;

#[test]
fn search_engine_supports_pinyin_polyphones_mixed_ranking_counts_mru_and_cancel() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
    insert_files(
        &mut store,
        root,
        &[
            (
                "季度报告_2026Q4.docx",
                "docx",
                FileCategory::Document,
                100,
                1,
            ),
            ("银行对账单.xlsx", "xlsx", FileCategory::Document, 100, 1),
            ("行业分析.pdf", "pdf", FileCategory::Document, 100, 1),
            ("微信Weixin.exe", "exe", FileCategory::App, 100, 1),
            ("alpha", "", FileCategory::Other, 10, 1),
            ("alpha_beta.txt", "txt", FileCategory::Document, 10, 1),
            ("my_alpha_notes.md", "md", FileCategory::Document, 10, 1),
            ("a_l_p_h_a_fuzzy.rs", "rs", FileCategory::Code, 10, 1),
            ("report.png", "png", FileCategory::Image, 10, 1),
            ("report.rs", "rs", FileCategory::Code, 10, 1),
            ("report.docx", "docx", FileCategory::Document, 10, 1),
        ],
    );

    let engine = SearchEngine::new();
    let cancel = AtomicU64::new(1);
    let empty_mru = HashMap::new();

    for (q, expected) in [
        ("jidubaogao", "季度报告_2026Q4.docx"),
        ("jdbg", "季度报告_2026Q4.docx"),
        ("yinhang", "银行对账单.xlsx"),
        ("weixin", "微信Weixin.exe"),
    ] {
        let (items, _) = engine
            .search(&store, q, FileCategory::All, 20, &empty_mru, &cancel, 1)
            .unwrap();
        assert!(
            items.iter().any(|it| it.title == expected),
            "{q} should match {expected}: {items:?}"
        );
    }

    // Polyphone: 银行 (yinhang) vs 行业 (hangye).
    let (hy, _) = engine
        .search(
            &store,
            "hang",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
        .unwrap();
    let hy_titles: Vec<&str> = hy.iter().map(|i| i.title.as_str()).collect();
    assert!(hy_titles.contains(&"银行对账单.xlsx"));
    assert!(hy_titles.contains(&"行业分析.pdf"));

    // Ranking order: exact > prefix > substring > fuzzy.
    let (ranked, _) = engine
        .search(
            &store,
            "alpha",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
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
        .search(
            &store,
            "report",
            FileCategory::Code,
            20,
            &empty_mru,
            &cancel,
            1,
        )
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
            .search(
                &store,
                "report",
                FileCategory::All,
                20,
                &empty_mru,
                &cancel,
                999
            )
            .is_none()
    );
}

#[test]
fn search_with_scores_returns_descending_scores_matching_items() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
    insert_files(
        &mut store,
        root,
        &[
            ("alpha", "", FileCategory::Other, 10, 1),
            ("alpha_beta.txt", "txt", FileCategory::Document, 10, 1),
            ("my_alpha_notes.md", "md", FileCategory::Document, 10, 1),
            ("a_l_p_h_a_fuzzy.rs", "rs", FileCategory::Code, 10, 1),
        ],
    );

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
#[ignore = "synthetic 100k to 2M benchmark; run with cargo test -p nianova-index --release -- --ignored --nocapture"]
fn bench_pinyin_search() {
    for size in [100_000, 500_000, 1_000_000, 2_000_000] {
        benchmark_size(size);
    }
}

fn benchmark_store(size: usize) -> IndexStore {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\Archive", false, false);
    let dirs: Vec<u32> = (0..200)
        .map(|i| store.insert_dir(root, &format!("项目目录_{i:03}"), false, false))
        .collect();

    let prefixes = [
        "季度报告",
        "会议纪要",
        "系统架构",
        "用户手册",
        "项目计划",
        "财务明细",
        "银行对账",
        "DesignSpec",
    ];
    let exts = [
        ("docx", FileCategory::Document),
        ("xlsx", FileCategory::Document),
        ("pdf", FileCategory::Document),
        ("rs", FileCategory::Code),
        ("png", FileCategory::Image),
    ];
    for i in 0..size {
        let dir_id = dirs[i % dirs.len()];
        let p = prefixes[i % prefixes.len()];
        let (ext, cat) = exts[i % exts.len()];
        let name = format!("{p}_2026_{i:06}.{ext}");
        store.insert_file(
            dir_id,
            &name,
            ext,
            cat,
            (i as u64) * 16,
            1_700_000_000,
            false,
            false,
        );
    }
    store
}

fn benchmark_size(size: usize) {
    let build_start = Instant::now();
    let store = benchmark_store(size);
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
    let bytes = store.estimated_bytes();

    let engine = SearchEngine::new();
    let cancel = AtomicU64::new(1);
    let context = crate::ranking::RankingContext::default();
    let catalog = std::collections::HashSet::new();
    for q in ["jidubaogao", "jdbg", "yinhang", "designspec"] {
        let mut samples = Vec::new();
        for _ in 0..21 {
            let t0 = Instant::now();
            let (hits, counts) = engine
                .search_ranked_with_scores(
                    &store,
                    q,
                    FileCategory::All,
                    50,
                    &context,
                    &catalog,
                    &cancel,
                    1,
                )
                .unwrap();
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(hits.len(), 50);
            assert!(counts.all >= 50);
        }
        let cold = samples.remove(0);
        samples.sort_by(f64::total_cmp);
        println!(
            "n={size} query={q:?} first={cold:.2}ms p50={:.2}ms p95={:.2}ms",
            samples[9], samples[18]
        );
    }
    println!(
        "{size} index built in {build_ms:.2}ms, arena estimate={} bytes ({:.2} MiB)",
        bytes,
        bytes as f64 / (1024.0 * 1024.0)
    );
}

#[test]
fn prefilter_preserves_polyphones_fuzzy_unicode_parent_hits_and_reload() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, "Project", false, false);
    for name in ["银行", "重庆", "alpha_beta", "résumé", "界面API", "龙"] {
        store.insert_file(root, name, "", FileCategory::Other, 1, 0, false, false);
    }
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);
    let mut restored = IndexStore::new();
    restored
        .load_snapshot(store.export_snapshot().unwrap())
        .unwrap();
    for arena in [&store, &restored] {
        for (q, expected) in [
            ("yinxing", "银行"),
            ("yinhang", "银行"),
            ("chongq", "重庆"),
            ("zhongq", "重庆"),
            ("alpbt", "alpha_beta"),
            ("resume", "résumé"),
            ("jmapi", "界面API"),
            ("project", "龙"),
        ] {
            let (hits, _) = engine
                .search(
                    arena,
                    q,
                    FileCategory::All,
                    10,
                    &HashMap::new(),
                    &generation,
                    1,
                )
                .unwrap();
            assert!(hits.iter().any(|h| h.title == expected), "{q}: {expected}");
        }
    }
}

#[test]
fn launcher_identity_preserves_distinct_shortcut_arguments() {
    let mut store = IndexStore::new();
    let mut first = make_entry("D:/One/Editor.lnk", "Editor", "D:/One", "lnk", false);
    first.category = FileCategory::App;
    let mut second = first.clone();
    second.path = "D:/Two/Editor.lnk".into();
    store.replace_launcher_apps(vec![
        first.clone().into(),
        first.into(),
        second.into(),
        crate::LauncherApp::Shell {
            aumid: "Editor.Package!App".into(),
            display_name: "Editor".into(),
            activity_ts: 0,
            install_dir: None,
            target_path: None,
        },
    ]);
    let (items, _) = SearchEngine::new()
        .search_ranked_with_scores(
            &store,
            "Editor",
            FileCategory::App,
            10,
            &crate::ranking::RankingContext::default(),
            &Default::default(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(
        items
            .iter()
            .filter(|(row, _)| row.file_entry.is_none() && row.command_id.is_none())
            .count(),
        1
    );
}

#[test]
fn ranked_pages_cover_1205_equal_score_hits() {
    use crate::ranked_page::*;
    let mut store = IndexStore::new();
    for i in 0..1205 {
        let directory = format!("D:/test/{i:04}");
        let path = format!("{directory}/report.txt");
        store.upsert_entry(&make_entry(&path, "report.txt", &directory, "txt", false));
    }
    let search = SearchEngine::new();
    let mut req = RankedPageRequest {
        query: "report".into(),
        category: FileCategory::All,
        page_size: 100,
        context: Default::default(),
        session_id: 1,
        cursor: None,
    };
    let generation = AtomicU64::new(1);
    let revision = RankedPageRevision::default();
    let mut recovered = Vec::new();
    let mut sizes = Vec::new();
    loop {
        let candidates = search
            .search_ranked_page_in_store(&store, &req, &Default::default(), &generation, 1)
            .unwrap();
        let page = finish_ranked_page(candidates, &req, revision);
        assert_eq!(page.counts.all, 1205);
        sizes.push(page.items.len());
        recovered.extend(page.items.into_iter().map(|item| result_key(&item)));
        req.cursor = page.next_cursor;
        if req.cursor.is_none() {
            break;
        }
        assert!(sizes.len() < 20);
    }
    assert_eq!(&sizes[..12], &[100; 12]);
    assert_eq!(&sizes[12..], &[5]);
    assert!(recovered.windows(2).all(|pair| pair[0] < pair[1]));
    let (quick, _) = search
        .search_ranked_with_scores(
            &store,
            "report",
            FileCategory::All,
            50,
            &req.context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    assert_eq!(
        recovered[..50],
        quick
            .iter()
            .map(|(item, _)| result_key(item))
            .collect::<Vec<_>>()
    );
}

#[test]
fn empty_ranked_pages_prioritize_apps_and_preserve_old_open_history() {
    use crate::ranked_page::*;
    use crate::ranking::{DAY_MS, RankingContext, UsageStats};
    let now = 1_750_000_000_000;
    let recent = now / 1000;
    let old = (now - 45 * DAY_MS) / 1000;
    let mut store = IndexStore::new();
    for (name, modified, created) in [
        ("edited.txt", recent - 30, old),
        ("copied.txt", old, recent - 10),
        ("used-file.txt", old + 10, old + 25),
        ("old.txt", old + 20, old),
    ] {
        let mut file = make_entry(&format!("D:/test/{name}"), name, "D:/test", "txt", false);
        file.modified_ts = modified;
        store.upsert_entry_with_created(&file, Some(created as u64));
    }
    let mut apps = Vec::new();
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    for (name, age, count, modified) in [
        ("frequent.exe", 2, 20, old),
        ("last-open.exe", 1, 1, old),
        ("old-history.exe", 40, 500, old + 50),
        ("updated.exe", 0, 0, old),
    ] {
        let path = format!("D:/test/{name}");
        let mut file = make_entry(&path, name, "D:/test", "exe", false);
        file.modified_ts = modified;
        let activity_ts = if name == "updated.exe" {
            recent - 20
        } else {
            0
        };
        apps.push(crate::LauncherApp::File {
            entry: file,
            activity_ts,
        });
        context.usage.insert(
            crate::exclusion::normalize_dir_key(&path),
            UsageStats {
                last_opened_at_ms: Some(now - age * DAY_MS),
                open_count: count,
            },
        );
    }
    context.usage.insert(
        crate::exclusion::normalize_dir_key("D:/test/used-file.txt"),
        UsageStats {
            last_opened_at_ms: Some(now - 45 * DAY_MS),
            open_count: 100,
        },
    );
    store.replace_launcher_apps(apps);
    let mut req = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 2,
        context: context.into(),
        session_id: 1,
        cursor: None,
    };
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);
    let mut titles = Vec::new();
    for _ in 0..5 {
        let page = engine
            .search_ranked_page_in_store(&store, &req, &Default::default(), &generation, 1)
            .unwrap();
        assert_eq!(page.counts.all, 8);
        let page = finish_ranked_page(page, &req, Default::default());
        titles.extend(page.items.into_iter().map(|item| item.title));
        req.cursor = page.next_cursor;
        if req.cursor.is_none() {
            break;
        }
    }
    assert!(req.cursor.is_none());
    assert_eq!(
        titles,
        [
            "frequent.exe",
            "last-open.exe",
            "old-history.exe",
            "updated.exe",
            "used-file.txt",
            "copied.txt",
            "edited.txt",
            "old.txt"
        ]
    );
}

fn collect_ranked_pages(
    engine: &SearchEngine,
    store: &IndexStore,
    request: &crate::ranked_page::RankedPageRequest,
    generation: &AtomicU64,
) -> Vec<nianova_ext_sdk::SearchResultItem> {
    use crate::ranked_page::*;
    let mut req = request.clone();
    let mut out = Vec::new();
    loop {
        let candidates = engine
            .search_ranked_page_in_store(store, &req, &Default::default(), generation, 1)
            .unwrap();
        let page = finish_ranked_page(candidates, &req, RankedPageRevision::default());
        assert!(page.items.len() <= usize::from(req.page_size));
        out.extend(page.items);
        req.cursor = page.next_cursor;
        if req.cursor.is_none() {
            break;
        }
        assert!(out.len() < 10_000, "cursor failed to advance");
    }
    out
}

#[test]
fn ranked_search_prioritizes_apps_usage_and_recency_preserving_exact_hits() {
    use crate::ranked_page::*;
    use crate::ranking::{DAY_MS, RankingContext, UsageStats};
    let now = 1_750_000_000_000;
    let now_sec = now / 1000;
    let day_sec = DAY_MS / 1000;
    let old_sec = now_sec - 60 * day_sec;
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);

    // Exact filename must beat fuzzy and path-only apps even when apps have heavy MRU.
    let mut store = IndexStore::new();
    let docs = store.insert_dir(NO_PARENT, "D:/docs", false, false);
    insert_files(
        &mut store,
        docs,
        &[("report.pdf", "pdf", FileCategory::Document, 10, old_sec)],
    );
    let tools = store.insert_dir(docs, "report.pdf-archive", false, false);
    insert_files(
        &mut store,
        tools,
        &[("unrelated.exe", "exe", FileCategory::App, 10, old_sec)],
    );
    let fuzzy_app_path = "D:/Apps/r_e_p_o_r_t.x_p_d_f.exe";
    let mut fuzzy_entry = make_entry(
        fuzzy_app_path,
        "r_e_p_o_r_t.x_p_d_f.exe",
        "D:/Apps",
        "exe",
        false,
    );
    fuzzy_entry.modified_ts = old_sec;
    store.replace_launcher_apps(vec![crate::LauncherApp::File {
        entry: fuzzy_entry,
        activity_ts: old_sec,
    }]);
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    context.usage.insert(
        crate::exclusion::normalize_dir_key("D:/docs/report.pdf-archive/unrelated.exe"),
        UsageStats {
            open_count: 5_000,
            last_opened_at_ms: Some(now),
        },
    );
    context.usage.insert(
        crate::exclusion::normalize_dir_key(fuzzy_app_path),
        UsageStats {
            open_count: 1_000,
            last_opened_at_ms: Some(now),
        },
    );
    let (hits, _) = engine
        .search_ranked_with_scores(
            &store,
            "report.pdf",
            FileCategory::All,
            10,
            &context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    let titles: Vec<&str> = hits.iter().map(|(item, _)| item.title.as_str()).collect();
    assert_eq!(titles.first(), Some(&"report.pdf"), "got {titles:?}");
    let pos = |name: &str| titles.iter().position(|t| *t == name).unwrap();
    assert!(pos("report.pdf") < pos("r_e_p_o_r_t.x_p_d_f.exe"));
    assert!(pos("r_e_p_o_r_t.x_p_d_f.exe") < pos("unrelated.exe"));

    // App name / pinyin priority: substring & pinyin apps outrank ordinary files.
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, "D:/work", false, false);
    for (name, cat, modified) in [
        (
            "code-work-notes.txt",
            FileCategory::Document,
            now_sec - 30 * day_sec,
        ),
        (
            "my-code-snippet.txt",
            FileCategory::Document,
            now_sec - 5 * day_sec,
        ),
        ("wx-notes.txt", FileCategory::Document, now_sec - 3_600),
    ] {
        store.insert_file(root, name, "txt", cat, 10, modified, false, false);
    }
    let mut vs_entry = make_entry(
        "D:/Apps/Code.exe",
        "Visual Studio Code",
        "D:/Apps",
        "exe",
        false,
    );
    vs_entry.modified_ts = old_sec;
    let mut wx_entry = make_entry("D:/Apps/Weixin.exe", "微信", "D:/Apps", "exe", false);
    wx_entry.modified_ts = old_sec;
    store.replace_launcher_apps(vec![
        crate::LauncherApp::File {
            entry: vs_entry,
            activity_ts: old_sec,
        },
        crate::LauncherApp::File {
            entry: wx_entry,
            activity_ts: old_sec,
        },
    ]);
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    context.usage.insert(
        crate::exclusion::normalize_dir_key("D:/Apps/Code.exe"),
        UsageStats {
            open_count: 8,
            last_opened_at_ms: Some(now - DAY_MS / 2),
        },
    );
    let (code_hits, _) = engine
        .search_ranked_with_scores(
            &store,
            "code",
            FileCategory::All,
            10,
            &context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    assert_eq!(code_hits[0].0.title, "Visual Studio Code");
    assert_eq!(
        code_hits
            .iter()
            .map(|(i, _)| i.title.as_str())
            .collect::<Vec<_>>(),
        [
            "Visual Studio Code",
            "code-work-notes.txt",
            "my-code-snippet.txt"
        ]
    );
    let (wx_hits, _) = engine
        .search_ranked_with_scores(
            &store,
            "wx",
            FileCategory::All,
            10,
            &context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    assert_eq!(wx_hits[0].0.title, "微信");

    // Same base score app > file; within files MRU > fresh modified > old.
    let mut store = IndexStore::new();
    store.insert_dir(NO_PARENT, "D:/notes", false, false);
    for (name, cat, created, modified) in [
        (
            "notes.txt",
            FileCategory::Document,
            old_sec,
            now_sec - 3_600,
        ),
        ("notes-used.txt", FileCategory::Document, old_sec, old_sec),
        (
            "notes-recent.txt",
            FileCategory::Document,
            old_sec,
            now_sec - 3_600,
        ),
        (
            "notes-old.txt",
            FileCategory::Document,
            old_sec - 40 * day_sec,
            old_sec - 40 * day_sec,
        ),
    ] {
        let mut entry = make_entry(&format!("D:/notes/{name}"), name, "D:/notes", "txt", false);
        entry.category = cat;
        entry.modified_ts = modified;
        store.upsert_entry_with_created(&entry, Some(created as u64));
    }
    let mut app_entry = make_entry("D:/notes/notes.exe", "notes.exe", "D:/notes", "exe", false);
    app_entry.modified_ts = old_sec;
    store.replace_launcher_apps(vec![crate::LauncherApp::File {
        entry: app_entry,
        activity_ts: old_sec,
    }]);
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    context.usage.insert(
        crate::exclusion::normalize_dir_key("D:/notes/notes-used.txt"),
        UsageStats {
            open_count: 20,
            last_opened_at_ms: Some(now - DAY_MS),
        },
    );
    let (hits, _) = engine
        .search_ranked_with_scores(
            &store,
            "notes",
            FileCategory::All,
            10,
            &context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    let titles: Vec<&str> = hits.iter().map(|(i, _)| i.title.as_str()).collect();
    let pos = |name: &str| titles.iter().position(|t| *t == name).unwrap();
    assert!(pos("notes.exe") < pos("notes.txt"), "got {titles:?}");
    assert!(
        pos("notes-used.txt") < pos("notes-recent.txt"),
        "got {titles:?}"
    );
    assert!(
        pos("notes-recent.txt") < pos("notes-old.txt"),
        "got {titles:?}"
    );

    // Quick top-50 and paged results agree on both scores and order across page boundaries.
    let mut store = IndexStore::new();
    for i in 0..135 {
        let dir = format!("D:/bulk/{i:04}");
        let path = format!("{dir}/report-{i:04}.txt");
        let mut entry = make_entry(&path, &format!("report-{i:04}.txt"), &dir, "txt", false);
        entry.modified_ts = old_sec + i as i64;
        store.upsert_entry(&entry);
    }
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    for i in [3usize, 70, 132] {
        let path = format!("d:/bulk/{i:04}/report-{i:04}.txt");
        context.usage.insert(
            path,
            UsageStats {
                open_count: 50,
                last_opened_at_ms: Some(now - DAY_MS),
            },
        );
    }
    let req = RankedPageRequest {
        query: "report".into(),
        category: FileCategory::All,
        page_size: 40,
        context: std::sync::Arc::new(context.clone()),
        session_id: 1,
        cursor: None,
    };
    let paged = collect_ranked_pages(&engine, &store, &req, &generation);
    let (quick, _) = engine
        .search_ranked_with_scores(
            &store,
            "report",
            FileCategory::All,
            50,
            &context,
            &Default::default(),
            &generation,
            1,
        )
        .unwrap();
    assert_eq!(paged.len(), 135);
    assert_eq!(
        paged[..50].iter().map(result_key).collect::<Vec<_>>(),
        quick.iter().map(|(i, _)| result_key(i)).collect::<Vec<_>>()
    );
    assert_eq!(
        paged[..50].iter().map(|i| i.score).collect::<Vec<_>>(),
        quick.iter().map(|(_, s)| *s).collect::<Vec<_>>()
    );
    assert!(paged.windows(2).all(|w| w[0].score >= w[1].score));
}

#[test]
fn empty_ranked_pages_five_bands_merge_and_category_filters() {
    use crate::ranked_page::*;
    use crate::ranking::{DAY_MS, RankingContext, UsageStats};

    let now = 1_750_000_000_000;
    let now_sec = now / 1000;
    let day_sec = 86_400i64;
    let day_ms = DAY_MS;
    let old_sec = now_sec - 120 * day_sec;

    let make_file = |dir: &str, name: &str, ext: &str, modified: i64, created: i64| {
        let mut entry = make_entry(&format!("{dir}/{name}"), name, dir, ext, false);
        entry.modified_ts = modified;
        (entry, created)
    };

    let build_files_store = || {
        let mut store = IndexStore::new();
        store.insert_dir(NO_PARENT, "D:/docs", false, false);
        for (name, modified, created) in [
            ("created-new.txt", old_sec, now_sec - 2 * day_sec),
            ("modified-new.txt", now_sec - 3 * day_sec, old_sec),
            ("stale.txt", now_sec - 20 * day_sec, old_sec),
            ("ancient.txt", now_sec - 90 * day_sec, old_sec),
            ("used-doc-a.txt", now_sec - 60 * day_sec, old_sec),
            ("used-doc-b.txt", now_sec - 50 * day_sec, old_sec),
        ] {
            let (entry, c) = make_file("D:/docs", name, "txt", modified, created);
            store.upsert_entry_with_created(&entry, Some(c as u64));
        }
        for (name, modified, created) in [
            ("used-indexed-app.exe", now_sec - 80 * day_sec, old_sec),
            ("other-indexed-app.exe", now_sec - 50 * day_sec, old_sec),
        ] {
            let (entry, c) = make_file("D:/portable", name, "exe", modified, created);
            store.upsert_entry_with_created(&entry, Some(c as u64));
        }
        store
    };
    let files_store = build_files_store();

    let app_file = |name: &str, activity: i64, modified: i64| {
        let mut entry = make_entry(&format!("D:/Apps/{name}"), name, "D:/Apps", "exe", false);
        entry.modified_ts = modified;
        crate::LauncherApp::File {
            entry,
            activity_ts: activity,
        }
    };
    let apps = vec![
        app_file("used-app-frequent.exe", 0, old_sec),
        app_file("used-app-recent.exe", 0, old_sec),
        app_file("reinstalled.exe", now_sec - 4 * day_sec, old_sec),
        app_file("other-app.exe", 0, now_sec - 40 * day_sec),
    ];
    let mut apps_store = IndexStore::new();
    apps_store.replace_launcher_apps(apps.clone());

    let mut combined = build_files_store();
    combined.replace_launcher_apps(apps);

    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    let usage_entries = [
        ("d:/apps/used-app-frequent.exe", 40u64, now - 2 * day_ms),
        ("d:/apps/used-app-recent.exe", 2u64, now - day_ms / 2),
        ("d:/portable/used-indexed-app.exe", 5u64, now - day_ms),
        ("d:/docs/used-doc-a.txt", 3u64, now - 5 * day_ms),
        ("d:/docs/used-doc-b.txt", 1u64, now - 10 * day_ms),
    ];
    for (key, open_count, last_opened_at_ms) in usage_entries {
        context.usage.insert(
            key.to_owned(),
            UsageStats {
                open_count,
                last_opened_at_ms: Some(last_opened_at_ms),
            },
        );
    }

    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);
    let base_req = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 5,
        context: std::sync::Arc::new(context.clone()),
        session_id: 7,
        cursor: None,
    };
    let expected_all = [
        "used-app-frequent.exe",
        "used-app-recent.exe",
        "used-indexed-app.exe",
        "reinstalled.exe",
        "other-app.exe",
        "other-indexed-app.exe",
        "used-doc-a.txt",
        "used-doc-b.txt",
        "created-new.txt",
        "modified-new.txt",
        "stale.txt",
        "ancient.txt",
    ];

    let single_titles: Vec<String> =
        collect_ranked_pages(&engine, &combined, &base_req, &generation)
            .into_iter()
            .map(|item| item.title)
            .collect();
    assert_eq!(single_titles, expected_all);

    // Simulate indexd (files) + local apps_store merging and keyset cursors.
    let mut merged_req = base_req.clone();
    let mut merged_titles = Vec::new();
    loop {
        let p_files = engine
            .search_ranked_page_in_store(
                &files_store,
                &merged_req,
                &Default::default(),
                &generation,
                1,
            )
            .unwrap();
        let p_apps = engine
            .search_ranked_page_in_store(
                &apps_store,
                &merged_req,
                &Default::default(),
                &generation,
                1,
            )
            .unwrap();
        let merged = finish_ranked_page(
            merge_ranked_candidates(vec![p_files, p_apps], merged_req.page_size),
            &merged_req,
            RankedPageRevision::default(),
        );
        assert_eq!(merged.counts.all, expected_all.len());
        merged_titles.extend(merged.items.into_iter().map(|item| item.title));
        merged_req.cursor = merged.next_cursor;
        if merged_req.cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        merged_titles.iter().map(String::as_str).collect::<Vec<_>>(),
        expected_all
    );

    // Category filter returns only that category in band order and keeps full counts.
    for (category, expected) in [
        (
            FileCategory::App,
            vec![
                "used-app-frequent.exe",
                "used-app-recent.exe",
                "used-indexed-app.exe",
                "reinstalled.exe",
                "other-app.exe",
                "other-indexed-app.exe",
            ],
        ),
        (
            FileCategory::Document,
            vec![
                "used-doc-a.txt",
                "used-doc-b.txt",
                "created-new.txt",
                "modified-new.txt",
                "stale.txt",
                "ancient.txt",
            ],
        ),
    ] {
        let req = RankedPageRequest {
            category,
            page_size: 2,
            ..base_req.clone()
        };
        let items = collect_ranked_pages(&engine, &combined, &req, &generation);
        assert_eq!(
            items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            expected
        );
        assert!(items.iter().all(|i| {
            i.file_entry
                .as_ref()
                .is_none_or(|entry| entry.category == category)
        }));
    }
}

#[test]
fn empty_ranked_pages_demote_recent_noise_and_keep_equal_scores_stable() {
    use crate::ranked_page::{RankedPageRequest, result_key};
    use crate::ranking::RankingContext;
    use std::cmp::Reverse;

    let now_ms = 1_750_000_000_000;
    let now_sec = now_ms / 1_000;
    let mut store = IndexStore::new();
    let folder = make_entry("D:/docs/ordinary", "ordinary", "D:/docs", "", true);
    store.upsert_entry_with_created(&folder, None);
    for (dir, name, ext, age) in [
        ("D:/docs", "b.txt", "txt", 14 * 86_400),
        ("D:/docs", "a.txt", "txt", 14 * 86_400),
        ("D:/docs", "older.txt", "txt", 14 * 86_400 + 1),
        ("D:/docs/CACHEDDATA", "hidden-tier.txt", "txt", 0),
        ("D:/docs", "trace.LOG", "LOG", 0),
        ("D:/docs", "scratch.tmp", "tmp", 0),
        ("D:/docs", "db.wal", "wal", 0),
        ("D:/docs", "db.shm", "shm", 0),
        ("D:/docs", "db.ldb", "ldb", 0),
        ("D:/docs", "trace.etl", "etl", 0),
        ("D:/docs", "prefetch.pf", "pf", 0),
        ("D:/docs", "app.cache", "cache", 0),
    ] {
        let mut file = make_entry(&format!("{dir}/{name}"), name, dir, ext, false);
        file.modified_ts = now_sec - age;
        store.upsert_entry_with_created(&file, None);
    }
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);
    let mut request = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 1,
        context: RankingContext {
            now_ms,
            ..Default::default()
        }
        .into(),
        session_id: 1,
        cursor: None,
    };
    let candidates = engine
        .search_ranked_page_in_store(&store, &request, &Default::default(), &generation, 1)
        .unwrap();
    assert_eq!(candidates.counts.all, 13);
    assert_eq!(candidates.counts.folder, 1);
    assert_eq!(candidates.counts.document, 4);
    let items = collect_ranked_pages(&engine, &store, &request, &generation);
    assert_eq!(items.len(), 12);
    assert_eq!(items[0].title, "a.txt");
    assert_eq!(items[1].title, "b.txt");
    assert_eq!(items[0].score, items[1].score);
    assert!(items.windows(2).all(|rows| {
        (Reverse(rows[0].score), result_key(&rows[0]))
            < (Reverse(rows[1].score), result_key(&rows[1]))
    }));
    assert!(items.iter().all(|item| item.title != "ordinary"));

    request.category = FileCategory::Document;
    let docs = collect_ranked_pages(&engine, &store, &request, &generation);
    assert_eq!(
        docs.iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "b.txt", "hidden-tier.txt", "older.txt"]
    );
}

#[test]
fn empty_ranked_pages_promote_opened_noise_and_demote_unopened_noise() {
    use crate::ranked_page::RankedPageRequest;
    use crate::ranking::{RankingContext, UsageStats};

    let now_ms = 1_750_000_000_000;
    let mut store = IndexStore::new();
    let mut context = RankingContext {
        now_ms,
        ..Default::default()
    };
    for (dir, name, ext, opened) in [
        ("D:/docs", "report.txt", "txt", false),
        ("D:/docs", "trace.log", "log", true),
        ("D:/docs/Cache", "cached.txt", "txt", true),
        ("D:/docs", "unopened.log", "log", false),
        ("D:/docs", "unopened.tmp", "tmp", false),
        ("D:/docs", "unopened.cache", "cache", false),
        ("D:/docs/Cache", "unopened.txt", "txt", false),
    ] {
        let path = format!("{dir}/{name}");
        let mut entry = make_entry(&path, name, dir, ext, false);
        entry.modified_ts = now_ms / 1_000;
        store.upsert_entry_with_created(&entry, None);
        if opened {
            context.usage.insert(
                crate::exclusion::normalize_dir_key(&path),
                UsageStats {
                    open_count: 1,
                    last_opened_at_ms: Some(now_ms),
                },
            );
        }
    }
    let request = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 1,
        context: context.into(),
        session_id: 1,
        cursor: None,
    };
    let items = collect_ranked_pages(&SearchEngine::new(), &store, &request, &AtomicU64::new(1));
    assert_eq!(
        items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        [
            "cached.txt",
            "trace.log",
            "report.txt",
            "unopened.txt",
            "unopened.cache",
            "unopened.log",
            "unopened.tmp",
        ]
    );
    assert!(items[1].score > items[2].score);
    assert!(items[2].score > items[3].score);
}

#[test]
fn empty_ranked_pages_cold_start_and_clock_skew_are_safe() {
    use crate::ranked_page::*;
    use crate::ranking::{DAY_MS, RankingContext, UsageStats};
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);

    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, "D:/cold", false, false);
    insert_files(
        &mut store,
        root,
        &[
            ("newer-old.txt", "txt", FileCategory::Document, 1, 2_000),
            ("older-old.txt", "txt", FileCategory::Document, 1, 1_000),
            ("newer-app.exe", "exe", FileCategory::App, 1, 1_500),
        ],
    );
    let mut ctx = RankingContext::default(); // now_ms == 0
    ctx.usage.insert(
        crate::exclusion::normalize_dir_key("d:/cold/newer-old.txt"),
        UsageStats {
            open_count: 100,
            last_opened_at_ms: Some(1_700_000_000_000),
        },
    );
    let req = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 2,
        context: std::sync::Arc::new(ctx),
        session_id: 1,
        cursor: None,
    };
    let items = collect_ranked_pages(&engine, &store, &req, &generation);
    assert_eq!(
        items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
        ["newer-app.exe", "newer-old.txt", "older-old.txt"]
    );

    // Clock skew: future last_opened clamped to now; negative timestamps ignored; extreme mtimes clamped.
    let now = 1_750_000_000_000i64;
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, "D:/skew", false, false);
    insert_files(
        &mut store,
        root,
        &[
            (
                "negative-history.txt",
                "txt",
                FileCategory::Document,
                1,
                now / 1000 - 40 * 86_400,
            ),
            ("huge-mtime.exe", "exe", FileCategory::App, 1, i64::MAX),
        ],
    );
    let mut context = RankingContext {
        now_ms: now,
        ..Default::default()
    };
    context.usage.insert(
        crate::exclusion::normalize_dir_key("d:/skew/huge-mtime.exe"),
        UsageStats {
            open_count: 2,
            last_opened_at_ms: Some(now + 5 * DAY_MS),
        },
    );
    context.usage.insert(
        crate::exclusion::normalize_dir_key("d:/skew/negative-history.txt"),
        UsageStats {
            open_count: 10,
            last_opened_at_ms: Some(-100),
        },
    );
    let req = RankedPageRequest {
        query: String::new(),
        category: FileCategory::All,
        page_size: 10,
        context: std::sync::Arc::new(context),
        session_id: 1,
        cursor: None,
    };
    let items = collect_ranked_pages(&engine, &store, &req, &generation);
    assert_eq!(items.len(), 2);
    // huge-mtime.exe was opened (future timestamp clamped to now) so sits in USED_APP band.
    assert_eq!(items[0].title, "huge-mtime.exe");
    assert_eq!(items[1].title, "negative-history.txt");
}

#[test]
fn ranked_page_rejects_stale_revision_and_query() {
    use crate::browse::BrowseError;
    use crate::ranked_page::*;
    let mut req = RankedPageRequest {
        query: "report".into(),
        category: FileCategory::All,
        page_size: 100,
        context: Default::default(),
        session_id: 1,
        cursor: None,
    };
    let revision = RankedPageRevision::default();
    req.cursor = Some(RankedPageCursor {
        query: req.query.clone(),
        category: req.category,
        session_id: req.session_id,
        revision,
        last_score: 100,
        last_key: "d:/test/report.txt".into(),
    });
    assert!(validate_ranked_page(&req, revision).is_ok());
    assert_eq!(
        validate_ranked_page(
            &req,
            RankedPageRevision {
                client: crate::browse::SearchRevision {
                    files: 1,
                    ..Default::default()
                },
                service: None
            }
        ),
        Err(BrowseError::CursorInvalid)
    );
    req.category = FileCategory::Image;
    assert_eq!(
        validate_ranked_page(&req, revision),
        Err(BrowseError::CursorInvalid)
    );
    req.category = FileCategory::All;
    req.query = "picture".into();
    assert_eq!(
        validate_ranked_page(&req, revision),
        Err(BrowseError::CursorInvalid)
    );
    req.cursor = None;
    req.page_size = 101;
    assert!(validate_ranked_page(&req, revision).is_err());
}

#[test]
fn ranked_title_highlights_cover_unicode_and_match_kinds() {
    use crate::{literal_title_highlights, ranked_title_highlights};
    use std::ops::Range;
    fn hit(title: &str, parent: &str) -> nianova_ext_sdk::SearchResultItem {
        crate::LauncherApp::from(make_entry(
            &format!("{parent}/{title}"),
            title,
            parent,
            "txt",
            false,
        ))
        .item(1)
    }
    let cases: &[(&str, &str, &[Range<usize>])] = &[
        ("预算", "Budget预算.xlsx", std::slice::from_ref(&(6..12))),
        ("yinhang", "银行账单.txt", std::slice::from_ref(&(0..6))),
        ("yh", "银行账单.txt", std::slice::from_ref(&(0..6))),
        ("chongqing", "重庆.txt", std::slice::from_ref(&(0..6))),
        ("abc", "a_b_c.txt", &[0..1, 2..3, 4..5]),
        ("预算", "🙂预算.xlsx", std::slice::from_ref(&(4..10))),
    ];
    for &(query, title, expected) in cases {
        assert_eq!(
            ranked_title_highlights(query, &[hit(title, "D:/test")])[0],
            expected,
            "{query} / {title}"
        );
    }
    assert_eq!(literal_title_highlights("i\u{307}", "İX"), vec![0..2]);
    assert!(ranked_title_highlights("D:/预算", &[hit("report.txt", "D:/预算")])[0].is_empty());
    assert_eq!(
        ranked_title_highlights("D:/预算/rep", &[hit("Report.txt", "D:/预算")])[0],
        vec![0..3]
    );
}

#[test]
#[ignore = "synthetic 2M item ranked-page benchmark"]
fn bench_ranked_pages() {
    use crate::ranked_page::*;
    let store = benchmark_store(2_000_000);
    let engine = SearchEngine::new();
    let generation = AtomicU64::new(1);
    let catalog = Default::default();
    let revision = RankedPageRevision::default();
    for query in ["jidubaogao", "jdbg", "yinhang", "designspec", "2026"] {
        let mut req = RankedPageRequest {
            query: query.into(),
            category: FileCategory::All,
            page_size: 100,
            context: Default::default(),
            session_id: 1,
            cursor: None,
        };
        let run = |request: &RankedPageRequest| {
            let page = engine
                .search_ranked_page_in_store(&store, request, &catalog, &generation, 1)
                .unwrap();
            assert_eq!(page.items.len(), 100);
            finish_ranked_page(page, request, revision)
        };
        if query != "2026" {
            let mut samples = (0..21)
                .map(|_| {
                    let started = Instant::now();
                    let _ = run(&req);
                    started.elapsed()
                })
                .collect::<Vec<_>>();
            samples.remove(0);
            samples.sort_unstable();
            println!(
                "first {query} p95={:.2}ms, page bound=101 records per worker",
                samples[18].as_secs_f64() * 1000.0
            );
        } else {
            for page_number in 1..=10 {
                let started = Instant::now();
                let page = run(&req);
                if matches!(page_number, 1 | 2 | 10) {
                    println!(
                        "broad page {page_number}: {:.2}ms",
                        started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                req.cursor = page.next_cursor;
            }
        }
    }
    println!(
        "arena size: {:.2} MiB",
        store.estimated_bytes() as f64 / 1048576.0
    );
}

// Refinement cache & allocation-free case folding.

use std::collections::HashSet;
use std::sync::atomic::Ordering as AtomicOrdering;

fn assert_same_search(
    shared: &SearchEngine,
    store: &IndexStore,
    query: &str,
    category: FileCategory,
    limit: usize,
    mru: &HashMap<String, i64>,
) {
    let generation = AtomicU64::new(7);
    let got = shared.search_with_scores(store, query, category, limit, mru, &generation, 7);
    let want =
        SearchEngine::new().search_with_scores(store, query, category, limit, mru, &generation, 7);
    assert_eq!(
        got, want,
        "shared engine differs from fresh engine for query={query:?} category={category:?} limit={limit}"
    );
}

#[test]
fn refinement_prefix_narrowing_matches_fresh_engine() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SearchEngine>();

    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
    let sub = store.insert_dir(root, "季度汇总", false, false);
    for (name, ext, cat) in [
        ("季度报告_2026Q4.docx", "docx", FileCategory::Document),
        ("季度报告_模板.docx", "docx", FileCategory::Document),
        ("季度报表汇总.xlsx", "xlsx", FileCategory::Document),
        ("季度报告封面.png", "png", FileCategory::Image),
        ("季刊.pdf", "pdf", FileCategory::Document),
        ("JIDU_Report.docx", "docx", FileCategory::Document),
        ("季度-JI-报.txt", "txt", FileCategory::Document),
    ] {
        for dir in [root, sub] {
            store.insert_file(dir, name, ext, cat, 10, 1, false, false);
        }
    }
    for i in 0..90 {
        for (dir, name, ext, cat) in [
            (
                root,
                format!("jidu_baogao_{i:02}.txt"),
                "txt",
                FileCategory::Document,
            ),
            (
                sub,
                format!("jige_code_{i:03}.rs"),
                "rs",
                FileCategory::Code,
            ),
            (
                root,
                format!("ji_tool_{i:02}.exe"),
                "exe",
                FileCategory::App,
            ),
        ] {
            store.insert_file(dir, &name, ext, cat, 10, 1, false, false);
        }
    }

    let shared = SearchEngine::new();
    let mru = HashMap::from([(r"D:\Work\季度报告_2026Q4.docx".to_owned(), 120)]);
    for (seq, limit) in [
        (["j", "ji", "jid", "jidu"].as_slice(), 10usize),
        (["j", "ji", "jid", "jidu"].as_slice(), 500),
        (["季", "季度", "季度报", "季度报告"].as_slice(), 3),
        (["季", "季度", "季度报", "季度报告"].as_slice(), 200),
    ] {
        for q in seq {
            for cat in [
                FileCategory::All,
                FileCategory::Document,
                FileCategory::Code,
                FileCategory::App,
            ] {
                assert_same_search(&shared, &store, q, cat, limit, &mru);
            }
        }
    }
    // Non-cacheable separator / whitespace queries interleaved between refinements.
    for q in ["ji", "work/ji", "jidu bao", "ji", "季度", "季度汇总/季"] {
        assert_same_search(&shared, &store, q, FileCategory::All, 50, &mru);
    }
}

#[test]
fn refinement_cache_invalidation_store_revision_catalog_and_cancel() {
    let mut store_a = IndexStore::new();
    let root_a = store_a.insert_dir(NO_PARENT, r"D:\AlphaRoot", false, false);
    for name in ["abacus_a.txt", "abandon_a.txt", "abc_notes_a.md"] {
        insert_files(
            &mut store_a,
            root_a,
            &[(name, "txt", FileCategory::Document, 10, 1)],
        );
    }
    let mut store_b = IndexStore::new();
    let root_b = store_b.insert_dir(NO_PARENT, r"D:\BetaRoot", false, false);
    for name in ["abacus_b.txt", "abc_extra_b.md", "abcd_b.docx"] {
        insert_files(
            &mut store_b,
            root_b,
            &[(name, "md", FileCategory::Document, 10, 1)],
        );
    }

    let shared = SearchEngine::new();
    let mru = HashMap::new();
    for (store, q) in [
        (&store_a, "ab"),
        (&store_a, "abc"),
        (&store_b, "abc"),
        (&store_b, "ab"),
        (&store_a, "abc"),
        (&store_a, "ab"),
    ] {
        assert_same_search(&shared, store, q, FileCategory::All, 50, &mru);
    }

    // Insertion / removal / compaction / clear on the same store must invalidate or be respected.
    insert_files(
        &mut store_a,
        root_a,
        &[("abc_fresh_insert.txt", "txt", FileCategory::Document, 10, 1)],
    );
    assert_same_search(&shared, &store_a, "abc", FileCategory::All, 50, &mru);
    store_a.remove_path(Path::new(r"D:\AlphaRoot\abacus_a.txt"));
    assert_same_search(&shared, &store_a, "abc", FileCategory::All, 50, &mru);
    store_a.remove_path(Path::new(r"D:\AlphaRoot\abc_fresh_insert.txt"));
    store_a.compact_in_place();
    store_a.shrink_to_fit();
    assert_same_search(&shared, &store_a, "abc", FileCategory::All, 50, &mru);
    store_a.clear();
    let root_a2 = store_a.insert_dir(NO_PARENT, r"D:\AlphaRoot", false, false);
    insert_files(
        &mut store_a,
        root_a2,
        &[("abc_after_clear.txt", "txt", FileCategory::Document, 10, 1)],
    );
    assert_same_search(&shared, &store_a, "abc", FileCategory::All, 50, &mru);

    // catalog_paths same-length replacement (fingerprint differs, len equal) and len change.
    let mut cat_store = IndexStore::new();
    let cat_root = cat_store.insert_dir(NO_PARENT, r"D:\CatRoot", false, false);
    for name in ["catalog_alpha.txt", "catalog_beta.txt", "catalog_gamma.txt"] {
        insert_files(
            &mut cat_store,
            cat_root,
            &[(name, "txt", FileCategory::Document, 10, 1)],
        );
    }
    let path_of = |needle: &str| {
        cat_store
            .files()
            .iter()
            .enumerate()
            .find(|(_, f)| f.is_alive() && cat_store.pool_str(f.name_off, f.name_len) == needle)
            .map(|(i, _)| cat_store.materialize_entry(i).path)
            .unwrap()
    };
    let cat_a = HashSet::from([path_of("catalog_alpha.txt")]);
    let cat_b = HashSet::from([path_of("catalog_beta.txt")]);
    let cat_both = HashSet::from([path_of("catalog_alpha.txt"), path_of("catalog_beta.txt")]);
    let context = crate::ranking::RankingContext::default();
    let generation = AtomicU64::new(5);
    let empty_mru = HashMap::new();
    for (q, catalog) in [
        ("cat", &cat_a),
        ("cata", &cat_a),
        ("cata", &cat_b),
        ("catal", &cat_both),
        ("catalog", &HashSet::new()),
        ("catalog", &cat_a),
    ] {
        let got = shared.search_ranked_with_scores(
            &cat_store,
            q,
            FileCategory::All,
            50,
            &context,
            catalog,
            &generation,
            5,
        );
        let want = SearchEngine::new().search_ranked_with_scores(
            &cat_store,
            q,
            FileCategory::All,
            50,
            &context,
            catalog,
            &generation,
            5,
        );
        assert_eq!(got, want, "catalog mismatch for query {q:?}");
    }

    // Empty queries release cache; cancelled queries must not poison or be cached.
    assert_same_search(
        &shared,
        &cat_store,
        "cat",
        FileCategory::All,
        50,
        &empty_mru,
    );
    assert_same_search(&shared, &cat_store, "", FileCategory::All, 50, &empty_mru);
    assert_same_search(
        &shared,
        &cat_store,
        "   ",
        FileCategory::All,
        50,
        &empty_mru,
    );
    assert_same_search(
        &shared,
        &cat_store,
        "cata",
        FileCategory::All,
        50,
        &empty_mru,
    );
    shared.clear_refinement_cache();
    assert_same_search(
        &shared,
        &cat_store,
        "cata",
        FileCategory::All,
        50,
        &empty_mru,
    );

    let expired = AtomicU64::new(99);
    assert!(
        shared
            .search_with_scores(
                &cat_store,
                "catalog",
                FileCategory::All,
                50,
                &empty_mru,
                &expired,
                1
            )
            .is_none()
    );
    assert_same_search(
        &shared,
        &cat_store,
        "cat",
        FileCategory::All,
        50,
        &empty_mru,
    );

    // Mid-scan cancellation race on a larger index: subsequent valid searches never use partial cache.
    let mut big = IndexStore::new();
    let big_root = big.insert_dir(NO_PARENT, r"D:\CancelRoot", false, false);
    for i in 0..12_000 {
        let name = format!("cancelprobe_{i:05}.txt");
        insert_files(
            &mut big,
            big_root,
            &[(name.as_str(), "txt", FileCategory::Document, 10, 1)],
        );
    }
    assert_same_search(&shared, &big, "cancelprobe", FileCategory::All, 20, &mru);
    let shared_gen = AtomicU64::new(1);
    let cancel_ref = &shared_gen;
    let cancel_done = std::sync::atomic::AtomicBool::new(false);
    let cancel_done_ref = &cancel_done;
    std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(1));
            cancel_ref.store(2, AtomicOrdering::Relaxed);
            cancel_done_ref.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let _ = shared.search_with_scores(
            &big,
            "cancelprobe012",
            FileCategory::All,
            20,
            &mru,
            &shared_gen,
            1,
        );
    });
    let gen_now = shared_gen.load(AtomicOrdering::Relaxed);
    let post_race = shared
        .search_with_scores(
            &big,
            "cancelprobe012",
            FileCategory::All,
            50,
            &mru,
            &shared_gen,
            gen_now,
        )
        .unwrap();
    let fresh_race = SearchEngine::new()
        .search_with_scores(
            &big,
            "cancelprobe012",
            FileCategory::All,
            50,
            &mru,
            &shared_gen,
            gen_now,
        )
        .unwrap();
    assert_eq!(
        post_race, fresh_race,
        "cache corrupted after cancellation race"
    );
}

#[test]
fn refinement_cache_65536_cap_boundary_and_overflow() {
    let mru = HashMap::new();
    // 65_536 untruncated hits: cached; 65_540 over cap: full scan fallback; both match fresh.
    for (root_name, dir_name, prefix, count, narrow) in [
        ("Exact", "ja", "ja", 65_536u32, "ja_6553"),
        ("Over", "jb", "jb", 65_540u32, "jb_06553"),
    ] {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, &format!(r"D:\{root_name}"), false, false);
        for i in 0..count {
            let name = format!("{dir_name}_{i:05}.txt");
            insert_files(
                &mut store,
                root,
                &[(name.as_str(), "txt", FileCategory::Document, 0, 0)],
            );
        }
        let shared = SearchEngine::new();
        assert_same_search(&shared, &store, prefix, FileCategory::All, 5, &mru);
        assert_same_search(&shared, &store, narrow, FileCategory::All, 20, &mru);
    }
}

#[test]
fn unicode_case_fallback_scores_and_utf8_boundaries() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, "QTestRoot", false, false);
    let exact_oracle_names = [
        "Été_Notes.txt",
        "ÉCOLE.txt",
        "Журнал_Записей.md",
        "Élan_中文混合_Журнал.txt",
        "Σχέδιο_Αρχείο.txt",
        "季报告_Quarter.txt",
    ];
    let exotic_names = ["İstanbul_笔记.txt", "Kelvin_报告.txt", "aİz_Ké.txt"];
    for name in exact_oracle_names.into_iter().chain(exotic_names) {
        insert_files(
            &mut store,
            root,
            &[(name, "txt", FileCategory::Document, 10, 1)],
        );
    }

    let shared = SearchEngine::new();
    let mru = HashMap::new();
    let oracle_score = |name: &str, query_lower: &str| -> Option<i64> {
        let hay = name.to_lowercase();
        if hay == query_lower {
            return Some(10_000);
        }
        if let Some(dot) = name.rfind('.')
            && dot > 0
            && name[..dot].to_lowercase() == query_lower
        {
            return Some(9_500);
        }
        if hay.starts_with(query_lower) {
            return Some(8_500);
        }
        hay.find(query_lower)
            .map(|pos| 6_500 - (pos.min(200) as i64))
    };

    for query in [
        "é",
        "É",
        "Été",
        "éCOLE",
        "élan",
        "ж",
        "Ж",
        "ЖУРНАЛ",
        "журнал",
        "σ",
        "Σ",
        "季度é",
        "笔记é",
        "中文",
    ] {
        let generation = AtomicU64::new(3);
        let got = shared
            .search_with_scores(&store, query, FileCategory::All, 100, &mru, &generation, 3)
            .unwrap();
        let want = SearchEngine::new()
            .search_with_scores(&store, query, FileCategory::All, 100, &mru, &generation, 3)
            .unwrap();
        assert_eq!(got, want, "shared vs fresh mismatch for {query}");

        let query_lower = query.trim().to_lowercase();
        // Root segment "QTestRoot" never matches these queries, so scores are pure name scores
        // for the 2-byte-preserving lowercase names.
        for (name, expected) in exact_oracle_names
            .iter()
            .map(|n| (*n, oracle_score(n, &query_lower)))
        {
            if let Some(exp_score) = expected {
                let hit = got.0.iter().find(|(item, _)| item.title == name);
                assert!(
                    hit.is_some(),
                    "expected hit for {name:?} with query {query:?}: {got:?}"
                );
                assert_eq!(
                    hit.unwrap().1,
                    exp_score,
                    "score mismatch for {name:?} query {query:?}"
                );
            }
        }
        // UTF-8 boundary / non-panic check on all returned titles and subtitles.
        for (item, score) in &got.0 {
            assert!(item.title.is_char_boundary(0));
            assert!(*score > 0);
        }
    }

    // Highlight ranges must always land on valid UTF-8 char boundaries for exotic folds.
    use crate::{literal_title_highlights, ranked_title_highlights};
    for (query, title) in [
        ("é", "Été_é.txt"),
        ("É", "Été_é.txt"),
        ("ж", "Журнал_ж.md"),
        ("İ", "İstanbul_İ.txt"),
        ("i\u{307}", "İstanbul_İ.txt"),
        ("K", "Kelvin_K.txt"),
        ("k", "Kelvin_K.txt"),
        ("σ", "Σίσυφος_σ.txt"),
        ("é季", "É季_é季.txt"),
    ] {
        let ranges = literal_title_highlights(query, title);
        assert!(
            !ranges.is_empty(),
            "expected literal highlight for {query} in {title}"
        );
        for r in &ranges {
            assert!(
                r.start < r.end && r.end <= title.len(),
                "bad range {r:?} in {title}"
            );
            assert!(title.is_char_boundary(r.start) && title.is_char_boundary(r.end));
        }
    }
    assert_eq!(
        literal_title_highlights("é", "Été_é.txt"),
        vec![0..2, 3..5, 6..8]
    );
    assert_eq!(
        literal_title_highlights("k", "Kelvin_K.txt"),
        vec![0..3, 9..12]
    );

    let mixed_hits: Vec<nianova_ext_sdk::SearchResultItem> = store
        .files()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.is_alive())
        .map(|(i, _)| crate::LauncherApp::from(store.materialize_entry(i)).item(1))
        .collect();
    for query in ["é", "É", "ж", "İ", "é季", "Été_Notes"] {
        let all_ranges = ranked_title_highlights(query, &mixed_hits);
        assert_eq!(all_ranges.len(), mixed_hits.len());
        for (item, ranges) in mixed_hits.iter().zip(all_ranges) {
            for r in ranges {
                assert!(r.start < r.end && r.end <= item.title.len());
                assert!(item.title.is_char_boundary(r.start) && item.title.is_char_boundary(r.end));
            }
        }
    }
}
