use super::*;

#[test]
fn search_engine_supports_pinyin_polyphones_mixed_ranking_counts_mru_and_cancel() {
    let mut store = IndexStore::new();
    let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
    store.insert_file(
        root,
        "季度报告_2026Q4.docx",
        "docx",
        FileCategory::Document,
        100,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "银行对账单.xlsx",
        "xlsx",
        FileCategory::Document,
        100,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "行业分析.pdf",
        "pdf",
        FileCategory::Document,
        100,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "微信Weixin.exe",
        "exe",
        FileCategory::App,
        100,
        1,
        false,
        false,
    );
    store.insert_file(root, "alpha", "", FileCategory::Other, 10, 1, false, false);
    store.insert_file(
        root,
        "alpha_beta.txt",
        "txt",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "my_alpha_notes.md",
        "md",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "a_l_p_h_a_fuzzy.rs",
        "rs",
        FileCategory::Code,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "report.png",
        "png",
        FileCategory::Image,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "report.rs",
        "rs",
        FileCategory::Code,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "report.docx",
        "docx",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );

    let engine = SearchEngine::new();
    let cancel = AtomicU64::new(1);
    let empty_mru = HashMap::new();

    // Full pinyin.
    let (items, _) = engine
        .search(
            &store,
            "jidubaogao",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
        .unwrap();
    assert!(items.iter().any(|it| it.title == "季度报告_2026Q4.docx"));

    // Pinyin initials.
    let (items, _) = engine
        .search(
            &store,
            "jdbg",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
        .unwrap();
    assert!(items.iter().any(|it| it.title == "季度报告_2026Q4.docx"));

    // Polyphone: 银行 (yinhang) vs 行业 (hangye).
    let (yh, _) = engine
        .search(
            &store,
            "yinhang",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
        .unwrap();
    assert!(yh.iter().any(|it| it.title == "银行对账单.xlsx"));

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

    // Mixed CJK / ASCII.
    let (wx, _) = engine
        .search(
            &store,
            "weixin",
            FileCategory::All,
            20,
            &empty_mru,
            &cancel,
            1,
        )
        .unwrap();
    assert!(wx.iter().any(|it| it.title == "微信Weixin.exe"));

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
    store.insert_file(root, "alpha", "", FileCategory::Other, 10, 1, false, false);
    store.insert_file(
        root,
        "alpha_beta.txt",
        "txt",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "my_alpha_notes.md",
        "md",
        FileCategory::Document,
        10,
        1,
        false,
        false,
    );
    store.insert_file(
        root,
        "a_l_p_h_a_fuzzy.rs",
        "rs",
        FileCategory::Code,
        10,
        1,
        false,
        false,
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
#[ignore = "synthetic 100k to 2M benchmark; run with cargo test -p nianlai-index --release -- --ignored --nocapture"]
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
fn empty_ranked_pages_prioritize_recently_used_apps_then_new_or_modified_items() {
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
            last_opened_at_ms: Some(now),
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
            "copied.txt",
            "updated.exe",
            "edited.txt",
            "old-history.exe",
            "old.txt",
            "used-file.txt"
        ]
    );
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
    fn hit(title: &str, parent: &str) -> nianlai_ext_sdk::SearchResultItem {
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
