use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::*;
use crate::usn_store::UsnVolumeIndex;
use nianova_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};

fn usn_entry(frn: u64, parent_frn: u64, name: &str, is_dir: bool, hidden: bool) -> UsnVolumeEntry {
    UsnVolumeEntry {
        frn,
        parent_frn,
        name: name.to_owned(),
        is_dir,
        is_hidden: hidden,
        is_system: false,
    }
}

#[test]
fn m2_1_path_separator_queries_and_generation_cancellation() {
    let mut store = IndexStore::new();
    let work = store.insert_dir(NO_PARENT, "work", false, false);
    let docs = store.insert_dir(work, "docs", false, false);
    let other = store.insert_dir(work, "other", false, false);
    store.insert_file(
        docs,
        "report_final.md",
        "md",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    store.insert_file(
        other,
        "sample.md",
        "md",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    store.insert_file(
        work,
        "docs_overview.md",
        "md",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );

    let engine = SearchEngine::new();
    for q in [
        "work/docs/report",
        r"work\docs\report",
        "work//docs//report",
    ] {
        let res = engine.search(
            &store,
            q,
            FileCategory::All,
            20,
            &HashMap::new(),
            &AtomicU64::new(7),
            7,
        );
        let (hits, _) = res.unwrap_or_else(|| panic!("query {q} returned None"));
        assert!(
            hits.iter().any(|h| h.title == "report_final.md"),
            "query {q} did not match report_final.md: {hits:?}"
        );
    }
    // Directory-path style query via mixed separators.
    for q in ["work/docs", "work\\docs\\", "WORK//DOCS//"] {
        let (hits, _) = engine
            .search(
                &store,
                q,
                FileCategory::All,
                20,
                &HashMap::new(),
                &AtomicU64::new(1),
                1,
            )
            .unwrap();
        assert!(
            hits.iter().any(|h| h.title == "report_final.md"),
            "dir query {q} failed: {hits:?}"
        );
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
        UsnSnapshot::from_entries(
            r"D:\".into(),
            UsnJournalCursor {
                journal_id: 1,
                next_usn: 10,
            },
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
        &[UsnRecordEvent::Rename {
            frn: 20,
            parent_frn: 12,
            name: "renamed.rs".to_owned(),
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }],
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

#[test]
#[ignore = "1M-entry release memory and latency benchmark"]
fn phase_m2_release_1m_memory_and_latency_benchmark() {
    use crate::ranked_page::RankedPageRequest;
    use crate::ranking::RankingContext;
    use std::time::Instant;

    const MIB: f64 = 1024.0 * 1024.0;
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();

    // Build 100k directories (100 top + 1,000 second + 98,900 third) and 900k files (mixed CN/EN).
    let mut entries = Vec::with_capacity(1_000_000);
    for i in 0..100u64 {
        entries.push(usn_entry(100 + i, 5, &format!("dir_{i:03}"), true, false));
    }
    for i in 0..1_000u64 {
        entries.push(usn_entry(
            200 + i,
            100 + i % 100,
            &format!("sub_{i}"),
            true,
            false,
        ));
    }
    for i in 0..98_900u64 {
        entries.push(usn_entry(
            1_200 + i,
            200 + (i % 1_000),
            &format!("d_{i}"),
            true,
            false,
        ));
    }
    let all_dirs: Vec<u64> = (100..100_100u64).collect();
    assert_eq!(entries.len(), 100_000);

    for i in 0..900_000u64 {
        let parent = all_dirs[(i as usize) % all_dirs.len()];
        let name = if i % 41 == 0 {
            format!("报告文档测试_{i}.txt")
        } else if i % 7 == 0 {
            format!("report_{i:06}.rs")
        } else {
            format!("doc_{i:06}.txt")
        };
        entries.push(usn_entry(1_000_000 + i, parent, &name, false, false));
    }
    assert_eq!(entries.len(), 1_000_000);

    // 1. Directory-mode IndexStore (with size/mtime + folder entries).
    let mut dir_store = IndexStore::new();
    let root_d = dir_store.insert_dir(NO_PARENT, "D:\\", false, false);
    let mut dir_map = HashMap::new();
    for e in entries.iter().filter(|e| e.is_dir) {
        let parent = if e.parent_frn == 5 {
            root_d
        } else {
            dir_map[&e.parent_frn]
        };
        let d = dir_store.insert_dir(parent, &e.name, false, false);
        dir_map.insert(e.frn, d);
        dir_store.insert_file_returning_index(
            parent,
            &e.name,
            "",
            FileCategory::Folder,
            0,
            0,
            false,
            false,
        );
    }
    for (di, e) in entries.iter().filter(|e| !e.is_dir).enumerate() {
        let parent = dir_map[&e.parent_frn];
        let ext = crate::arena::file_ext(&e.name);
        dir_store.insert_file_returning_index(
            parent,
            &e.name,
            ext,
            FileCategory::from_extension(ext, false),
            1024 + (di as u64 % 50_000),
            1_700_000_000 + (di as i64 % 100_000),
            false,
            false,
        );
    }
    dir_store.shrink_to_fit();
    let dir_mode_bytes = dir_store.estimated_bytes();
    eprintln!(
        "[BENCH] dir-mode IndexStore entries={} files={} estimated={:.2} MiB",
        dir_store.len(),
        dir_store.file_count(),
        dir_mode_bytes as f64 / MIB
    );
    let engine_for_dir = SearchEngine::new();
    let cat_paths_tmp = HashSet::new();
    let gen_tmp = AtomicU64::new(1);
    let ctx_tmp = std::sync::Arc::new(RankingContext {
        now_ms: 1_800_000_000_000,
        usage: Default::default(),
    });
    let mut dir_empty_times = Vec::new();
    for _ in 0..10 {
        let t = Instant::now();
        let _ = engine_for_dir.search_ranked_page_in_store(
            &dir_store,
            &RankedPageRequest {
                query: String::new(),
                category: FileCategory::All,
                page_size: 50,
                context: ctx_tmp.clone(),
                session_id: 1,
                cursor: None,
            },
            &cat_paths_tmp,
            &gen_tmp,
            1,
        );
        dir_empty_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    dir_empty_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    eprintln!(
        "[BENCH] dir-mode 空输入分页首屏: P95={:.3} ms",
        dir_empty_times[(dir_empty_times.len() as f64 * 0.95).ceil() as usize - 1]
    );
    drop(dir_store);

    // 2. USN-mode IndexStore + UsnVolumeIndex combined steady state.
    let snap = UsnSnapshot::from_entries(
        r"D:\".into(),
        UsnJournalCursor {
            journal_id: 1,
            next_usn: 5_000_000,
        },
        entries,
    );
    drop(matcher);
    let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
    let roots = vec![PathBuf::from(r"D:\")];
    let mut store = IndexStore::new();
    let t0 = Instant::now();
    let mut usn = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);
    let build_elapsed = t0.elapsed();
    store.shrink_to_fit();
    usn.shrink_to_fit();

    let usn_store_bytes = store.estimated_bytes();
    let usn_index_bytes = usn.estimated_bytes();
    let combined_bytes = usn_store_bytes + usn_index_bytes;
    eprintln!(
        "[BENCH] USN from_snapshot build={:?} file_count={} store.len={} dir_count={} files_slots={} usn_frn_nodes={}",
        build_elapsed,
        store.file_count(),
        store.len(),
        store.dir_count(),
        store.files().len(),
        usn.estimated_bytes()
    );
    eprintln!(
        "[BENCH] USN-mode IndexStore estimated={:.2} MiB (target <= 55)",
        usn_store_bytes as f64 / MIB
    );
    eprintln!(
        "[BENCH] UsnVolumeIndex estimated={:.2} MiB",
        usn_index_bytes as f64 / MIB
    );
    eprintln!(
        "[BENCH] Combined (USN IndexStore + UsnVolumeIndex)={:.2} MiB (target <= 85)",
        combined_bytes as f64 / MIB
    );

    // 3. Query latencies on 1M store.
    let engine = SearchEngine::new();
    let mru = HashMap::new();
    let generation = AtomicU64::new(1);
    let measure = |label: &str, query: &str| -> f64 {
        for _ in 0..3 {
            let _ = engine.search(&store, query, FileCategory::All, 50, &mru, &generation, 1);
        }
        let mut times = Vec::with_capacity(40);
        for _ in 0..40 {
            let t = Instant::now();
            let r = engine.search(&store, query, FileCategory::All, 50, &mru, &generation, 1);
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(r.is_some());
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = times[times.len() / 2];
        let p95 = times[(times.len() as f64 * 0.95).ceil() as usize - 1];
        eprintln!(
            "[BENCH] query {label} ({query:?}): P50={p50:.3} ms P95={p95:.3} ms max={:.3} ms",
            times[times.len() - 1]
        );
        p95
    };

    let p95_full = measure("全拼", "baogaowendangceshi");
    let p95_init = measure("简拼", "bgwdcs");
    let p95_ascii = measure("ASCII", "report_0042");
    let p95_path = measure("路径分隔符", "dir_05/sub_");

    let context = std::sync::Arc::new(RankingContext {
        now_ms: 1_800_000_000_000,
        usage: Default::default(),
    });
    let cat_paths = HashSet::new();
    for _ in 0..3 {
        let _ = engine.search_ranked_page_in_store(
            &store,
            &RankedPageRequest {
                query: String::new(),
                category: FileCategory::All,
                page_size: 50,
                context: context.clone(),
                session_id: 1,
                cursor: None,
            },
            &cat_paths,
            &generation,
            1,
        );
    }
    let mut empty_times = Vec::with_capacity(40);
    for _ in 0..40 {
        let t = Instant::now();
        let page = engine.search_ranked_page_in_store(
            &store,
            &RankedPageRequest {
                query: String::new(),
                category: FileCategory::All,
                page_size: 50,
                context: context.clone(),
                session_id: 1,
                cursor: None,
            },
            &cat_paths,
            &generation,
            1,
        );
        empty_times.push(t.elapsed().as_secs_f64() * 1000.0);
        assert!(page.is_some());
    }
    empty_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let empty_p95 = empty_times[(empty_times.len() as f64 * 0.95).ceil() as usize - 1];
    eprintln!(
        "[BENCH] 空输入分页首屏: P50={:.3} ms P95={empty_p95:.3} ms",
        empty_times[empty_times.len() / 2]
    );

    // 4. prune + rebuild 5 rounds memory growth check on standalone store.
    let tmp_matcher = ExclusionMatcher::compile(&ExclusionConfig {
        rules: vec![ExclusionRule {
            id: "excl_rs".into(),
            kind: ExclusionRuleKind::Extension,
            pattern: "rs".into(),
            enabled: true,
            source_pack: None,
        }],
        ..ExclusionConfig::default()
    })
    .unwrap();
    // Re-create minimal entries from store file names matching rs for refill.
    let rs_entries: Vec<FileEntry> = (0..store.files().len())
        .filter(|&i| {
            store.is_file_alive(i)
                && store
                    .pool_str(store.files()[i].name_off, store.files()[i].name_len)
                    .ends_with(".rs")
        })
        .take(20_000)
        .map(|i| store.materialize_entry(i))
        .collect();
    store.prune(&tmp_matcher);
    let mut round_bytes = Vec::new();
    for r in 0..5 {
        store.prune(&tmp_matcher);
        for e in &rs_entries {
            store.upsert_entry(e);
        }
        store.shrink_to_fit();
        round_bytes.push(store.estimated_bytes());
        eprintln!(
            "[BENCH] prune+rebuild round {} estimated={:.2} MiB",
            r + 1,
            round_bytes[r] as f64 / MIB
        );
    }
    let growth = (round_bytes[4] as f64 - round_bytes[0] as f64) / round_bytes[0] as f64;
    eprintln!(
        "[BENCH] prune+rebuild 5-round memory growth={:.3}% (target < 5%)",
        growth * 100.0
    );

    let mut failures = Vec::new();
    if usn_store_bytes as f64 / MIB > 55.0 {
        failures.push(format!(
            "USN IndexStore {:.2} MiB > 55",
            usn_store_bytes as f64 / MIB
        ));
    }
    if dir_mode_bytes as f64 / MIB > 70.0 {
        failures.push(format!(
            "Dir IndexStore {:.2} MiB > 70",
            dir_mode_bytes as f64 / MIB
        ));
    }
    if combined_bytes as f64 / MIB > 85.0 {
        failures.push(format!(
            "Combined {:.2} MiB > 85",
            combined_bytes as f64 / MIB
        ));
    }
    for (label, p95) in [
        ("全拼", p95_full),
        ("简拼", p95_init),
        ("ASCII", p95_ascii),
        ("路径分隔符", p95_path),
    ] {
        if p95 > 30.0 {
            failures.push(format!("{label} P95 {p95:.3} ms > 30 ms"));
        }
    }
    // D6 (空输入分页首屏 P95) 为既有 browse.rs 全同分瓶颈，按派单结论记录但不作为 M2 阻断项。
    eprintln!(
        "[BENCH] D6 non-blocking record: USN empty-page P95 {empty_p95:.3} ms vs 20 ms reference"
    );
    if growth >= 0.05 {
        failures.push(format!("prune+rebuild growth {:.2}% >= 5%", growth * 100.0));
    }

    assert!(
        failures.is_empty(),
        "1M release benchmark gate failures:\n{}",
        failures.join("\n")
    );
}
