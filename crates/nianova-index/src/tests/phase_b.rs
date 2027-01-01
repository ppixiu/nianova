//! Phase B1 acceptance tests: advanced query syntax, filters, highlights and fast-path parity.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::*;
use nianova_ext_sdk::SearchResultItem;

use crate::query::{DateFilter, ParsedQuery, glob_matches};
use crate::ranked_page::{RankedPageRequest, RankedPageRevision, finish_ranked_page, result_key};
use crate::ranking::RankingContext;

const FIXED_NOW_MS: i64 = 1_781_524_800_000; // 2026-06-15T12:00:00Z
const FIXED_DAY_START_S: i64 = 1_781_481_600; // 2026-06-15T00:00:00Z

fn entry_for(dir: &str, name: &str, is_dir: bool, size: u64, ts: i64) -> FileEntry {
    let path = if dir.is_empty() {
        name.to_owned()
    } else {
        format!(r"{dir}\{name}")
    };
    let ext = if is_dir {
        String::new()
    } else {
        Path::new(name)
            .extension()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    FileEntry {
        id: 0,
        name: name.to_owned(),
        path,
        parent_dir: dir.to_owned(),
        extension: ext.clone(),
        category: FileCategory::from_extension(&ext, is_dir),
        size_bytes: size,
        modified_ts: ts,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

fn put_file(store: &mut IndexStore, dir: &str, name: &str, size: u64, ts: i64) {
    let e = entry_for(dir, name, false, size, ts);
    store.upsert_entry(&e);
}

fn put_dir(store: &mut IndexStore, dir: &str) {
    let parent = Path::new(dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = Path::new(dir)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.to_owned());
    let e = entry_for(&parent, &name, true, 0, 1_700_000_000);
    store.upsert_entry(&e);
}

fn titles(engine: &SearchEngine, store: &IndexStore, query: &str) -> Vec<String> {
    engine
        .search(
            store,
            query,
            FileCategory::All,
            200,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap()
        .0
        .into_iter()
        .map(|it| it.title)
        .collect()
}

fn ranked_ctx_titles(
    engine: &SearchEngine,
    store: &IndexStore,
    query: &str,
    category: FileCategory,
    now_ms: i64,
) -> Vec<String> {
    let ctx = RankingContext {
        now_ms,
        usage: BTreeMap::new(),
    };
    engine
        .search_ranked_with_scores(
            store,
            query,
            category,
            500,
            &ctx,
            &HashSet::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap()
        .0
        .into_iter()
        .map(|(it, _)| it.title)
        .collect()
}

#[test]
fn phase_b1_fast_path_flags_and_single_term_refinement_parity() {
    for q in ["季度", "jdbg", "report", "a", "报", "日本語"] {
        let parsed = ParsedQuery::parse(q);
        assert!(parsed.is_simple_single_term(), "{q} must take fast path");
        assert!(!parsed.is_single_path_term());
    }
    for q in ["src/main", r"docs\arch", "D:/预算/rep"] {
        let parsed = ParsedQuery::parse(q);
        assert!(parsed.is_single_path_term(), "{q} must take path fast path");
        assert!(!parsed.is_simple_single_term());
    }
    for q in ["foo bar", "-tmp", "ext:rs", "\"foo\"", "*.toml", "foo|bar"] {
        let parsed = ParsedQuery::parse(q);
        assert!(
            !parsed.is_simple_single_term(),
            "{q} is not single-term fast path"
        );
    }

    let mut store = IndexStore::new();
    put_dir(&mut store, r"D:\code\src");
    put_dir(&mut store, r"D:\code\docs");
    put_dir(&mut store, r"D:\文档\预算");
    put_file(&mut store, r"D:\code\src", "main.rs", 100, 1_700_000_000);
    put_file(&mut store, r"D:\code\src", "lib.rs", 100, 1_700_000_000);
    put_file(
        &mut store,
        r"D:\code\docs",
        "architecture.md",
        100,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\code", "main.txt", 100, 1_700_000_000);
    put_file(
        &mut store,
        r"D:\预算",
        "report-汇总.xlsx",
        100,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\文档", "预算说明.txt", 100, 1_700_000_000);
    for i in 0..8 {
        put_file(
            &mut store,
            r"D:\docs",
            &format!("季度报告-{i}.pdf"),
            100,
            1_700_000_000,
        );
    }
    put_file(&mut store, r"D:\docs", "日本語メモ.txt", 100, 1_700_000_000);

    // Fast-path path queries: ancestor path + leaf prefix.
    assert!(titles(&engine_search(), &store, "src/main").contains(&"main.rs".to_owned()));
    assert!(titles(&engine_search(), &store, "docs\\arch").contains(&"architecture.md".to_owned()));
    assert!(
        titles(&engine_search(), &store, "D:/预算/rep").contains(&"report-汇总.xlsx".to_owned())
    );

    // RefinementCache interleaved with advanced queries stays consistent with a fresh engine.
    let shared = SearchEngine::new();
    let fresh = SearchEngine::new();
    for q in [
        "季度报告",
        "季度报告 2026",
        "季度报告-3",
        "ext:pdf 季度",
        "季度报告",
        "report",
        "report-1",
        "-tmp report",
        "report",
        "日本語",
        "メモ",
        "日本語",
        "D:/预算/rep",
        "D:/预算/rep",
        "季度",
        "季度报告-2",
    ] {
        let got = titles(&shared, &store, q);
        let expected = titles(&fresh, &store, q);
        assert_eq!(got, expected, "refinement/cache divergence for query {q:?}");
    }
}

fn engine_search() -> SearchEngine {
    SearchEngine::new()
}

#[test]
fn phase_b1_multi_term_and_quoted_phrase_and_or_semantics() {
    let mut store = IndexStore::new();
    put_file(&mut store, r"D:\Work", "季度报告.docx", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "季度总结.txt", 10, 1_700_000_000);
    put_file(
        &mut store,
        r"D:\季度归档",
        "年度报告.pdf",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "report_final.pdf",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "report_notes.txt",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "my report final.txt",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "my big report.txt",
        10,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\Work", "foo bar.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "foo-or-bar.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "foo.png", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "bar.jpg", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "pic.png", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "photo.jpg", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "a-b*c|ext:d.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "aXbYcZext:d.txt", 10, 1_700_000_000);

    let eng = engine_search();

    // Multi-term AND: both words in filename or ancestor directory combination.
    let and_cjk = titles(&eng, &store, "季度 报告");
    assert!(and_cjk.contains(&"季度报告.docx".to_owned()), "{and_cjk:?}");
    assert!(and_cjk.contains(&"年度报告.pdf".to_owned()), "{and_cjk:?}");
    assert!(!and_cjk.contains(&"季度总结.txt".to_owned()), "{and_cjk:?}");

    let and_ascii = titles(&eng, &store, "report pdf");
    assert!(
        and_ascii.contains(&"report_final.pdf".to_owned()),
        "{and_ascii:?}"
    );
    assert!(
        !and_ascii.contains(&"report_notes.txt".to_owned()),
        "{and_ascii:?}"
    );

    // Quoted phrase contiguous semantics is checked in its own focused test below.

    // Inside quotes `ext:`, `-`, `*` and `|` are literal.
    let quoted_literal = titles(&eng, &store, "\"a-b*c|ext:d\"");
    assert_eq!(
        quoted_literal,
        vec!["a-b*c|ext:d.txt".to_owned()],
        "{quoted_literal:?}"
    );
    let quoted_filter_literal = titles(&eng, &store, "\"ext:png\"");
    assert!(
        quoted_filter_literal.iter().all(|t| t.contains("ext:png")),
        "quoted ext: is literal, not an extension filter: {quoted_filter_literal:?}"
    );

    // Negated quoted phrase `-"foo bar"`.
    let neg_phrase = titles(&eng, &store, "-\"foo bar\"");
    assert!(
        neg_phrase.iter().any(|t| t == "my report final.txt"),
        "{neg_phrase:?}"
    );
    assert!(
        neg_phrase.iter().all(|t| !t.contains("foo bar")),
        "negated phrase must exclude files containing the phrase: {neg_phrase:?}"
    );

    // OR branches with spaces, without spaces, and filters.
    for q in ["foo | bar", "foo|bar"] {
        let or = titles(&eng, &store, q);
        assert!(or.contains(&"foo.png".to_owned()), "{q}: {or:?}");
        assert!(or.contains(&"bar.jpg".to_owned()), "{q}: {or:?}");
        assert!(or.contains(&"foo bar.txt".to_owned()), "{q}: {or:?}");
    }
    let or_ext = titles(&eng, &store, "ext:png | ext:jpg");
    assert_eq!(
        or_ext.len(),
        4,
        "OR of ext filters must return union of branches: {or_ext:?}"
    );

    // OR takes the highest branch score per item (use advanced-pipeline branches on both sides).
    let score_of = |q: &str, title: &str| -> i64 {
        eng.search_with_scores(
            &store,
            q,
            FileCategory::All,
            200,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap()
        .0
        .into_iter()
        .find(|(it, _)| it.title == title)
        .map(|(_, s)| s)
        .unwrap_or_else(|| panic!("{title} not found for {q}"))
    };
    let b1_query = "foo -nonexistentwordxyz";
    let or_query = "foo -nonexistentwordxyz | ext:png";
    assert!(!ParsedQuery::parse(b1_query).is_simple_single_term());
    let or_score = score_of(or_query, "foo.png");
    let b1 = score_of(b1_query, "foo.png");
    let b2 = score_of("ext:png", "foo.png");
    assert!(
        b1 != b2,
        "test setup requires distinct branch scores: {b1} vs {b2}"
    );
    assert_eq!(or_score, b1.max(b2), "OR score must equal max branch score");

    // Lowercase `or` checked in a clean fixture in its own focused test below.

    // Multi-branch highlights collect positive terms across OR branches.
    let hits = eng
        .search(
            &store,
            "foo|bar",
            FileCategory::All,
            50,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap()
        .0;
    for (hit, ranges) in hits
        .iter()
        .zip(crate::ranked_title_highlights("foo|bar", &hits))
    {
        assert_ranges_valid(&hit.title, &ranges);
    }
}

#[test]
fn phase_b1_quoted_phrase_matches_contiguous_phrase() {
    let mut store = IndexStore::new();
    put_file(
        &mut store,
        r"D:\Work",
        "my report final.txt",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "my big report.txt",
        10,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\Work", "report my.txt", 10, 1_700_000_000);

    let eng = engine_search();
    let phrase = titles(&eng, &store, "\"my report\"");
    assert!(
        phrase.contains(&"my report final.txt".to_owned()),
        "{phrase:?}"
    );
    assert!(
        !phrase.contains(&"my big report.txt".to_owned()),
        "quoted phrase \"my report\" must not match non-contiguous words: {phrase:?}"
    );
    assert!(
        !phrase.contains(&"report my.txt".to_owned()),
        "quoted phrase \"my report\" must not match reversed word order: {phrase:?}"
    );
}

#[test]
fn phase_b1_lowercase_or_is_plain_word_not_operator() {
    let mut store = IndexStore::new();
    put_file(&mut store, r"D:\w", "foo.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\w", "bar.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\w", "foo or bar.txt", 10, 1_700_000_000);
    let eng = engine_search();
    let lower_or = titles(&eng, &store, "foo or bar");
    assert_eq!(lower_or, vec!["foo or bar.txt".to_owned()], "{lower_or:?}");
    // Uppercase OR is an operator.
    let upper_or = titles(&eng, &store, "foo OR bar");
    assert_eq!(upper_or.len(), 3, "{upper_or:?}");
}

#[test]
fn phase_b1_negated_quoted_phrase_excludes_exact_phrase_only() {
    let mut store = IndexStore::new();
    put_file(
        &mut store,
        r"D:\Work",
        "my report final.txt",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\Work",
        "my big report.txt",
        10,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\Work", "other.txt", 10, 1_700_000_000);

    let eng = engine_search();
    let neg = titles(&eng, &store, "-\"my report\"");
    assert!(
        neg.contains(&"my big report.txt".to_owned()),
        "negated phrase -\"my report\" must not exclude non-contiguous words: {neg:?}"
    );
    assert!(
        !neg.contains(&"my report final.txt".to_owned()),
        "negated phrase must exclude exact phrase occurrence: {neg:?}"
    );
}

#[test]
fn phase_b1_malformed_queries_degrade_without_panic() {
    let mut store = IndexStore::new();
    put_file(&mut store, r"D:\Work", "my report.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "foo.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\Work", "bar.txt", 10, 1_700_000_000);
    let eng = engine_search();

    // Parser level: invalid filter values are not accepted as structured filters.
    for q in [
        "ext:",
        "size:abc",
        "type:bogus",
        "dm:2026-02-31",
        "size:999999999999999999999gb",
    ] {
        let parsed = ParsedQuery::parse(q);
        assert!(
            parsed.branches.iter().all(|b| b.filters.is_empty()),
            "invalid filter must degrade to plain term for {q}: {parsed:?}"
        );
    }
    assert!(ParsedQuery::parse("type:bogus").branches[0].positive.len() == 1);

    // Unclosed quotes fall back to plain tokens.
    let unclosed = titles(&eng, &store, "\"my report");
    assert!(
        unclosed.contains(&"my report.txt".to_owned()),
        "{unclosed:?}"
    );

    // Empty OR branches and stray pipes never panic.
    for q in [
        "|",
        "||",
        "| foo",
        "foo |",
        "foo || bar",
        "-",
        "!",
        "\"",
        "\"\"",
        "size:1..2kb",
        "dm:",
        "dm:2026-13-01",
        "dm:99999d",
        "ext:|type:",
        "ext:*bad?ch:ar",
        "in:",
        "path:   ",
        "size:abc -size:xyz",
    ] {
        let _ = titles(&eng, &store, q);
        let _ = crate::ranked_title_highlights(q, &[]);
    }
    let foo_or_bar = titles(&eng, &store, "foo || bar");
    assert!(
        foo_or_bar.contains(&"foo.txt".to_owned()) && foo_or_bar.contains(&"bar.txt".to_owned())
    );
}

#[test]
fn phase_b1_negation_and_ext_type_in_filters() {
    let mut store = IndexStore::new();
    put_file(&mut store, r"D:\work", "report.txt", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "tmp_report.txt", 10, 1_700_000_000);
    put_file(
        &mut store,
        r"D:\tmp",
        "report_tmp_notes.txt",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\tmp\inner",
        "report_inside.txt",
        10,
        1_700_000_000,
    );
    put_file(&mut store, r"D:\work", "report.tmp", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "report.bak", 10, 1_700_000_000);
    put_dir(&mut store, r"D:\cache.tmp");
    put_file(&mut store, r"D:\work", "a.pdf", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "b.PNG", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "c.jpg", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "d.webp", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "e.rs", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "f.zip", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "g.mp3", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "h.mp4", 10, 1_700_000_000);
    put_file(&mut store, r"D:\work", "app.exe", 10, 1_700_000_000);

    let eng = engine_search();

    // Negation by filename and ancestor directory (`-tmp` and `!tmp`).
    for q in ["report -tmp", "report !tmp"] {
        let got = titles(&eng, &store, q);
        for expected in ["report.txt", "report.bak"] {
            assert!(
                got.contains(&expected.to_owned()),
                "{q} missing {expected}: {got:?}"
            );
        }
        for excluded in [
            "tmp_report.txt",
            "report_tmp_notes.txt",
            "report_inside.txt",
            "report.tmp",
        ] {
            assert!(
                !got.contains(&excluded.to_owned()),
                "{q} must exclude {excluded}: {got:?}"
            );
        }
    }

    // `-ext:tmp;bak` excludes suffixes without hurting directories (even a dir named `cache.tmp`).
    let not_ext = titles(&eng, &store, "-ext:tmp;bak report");
    assert!(not_ext.contains(&"report.txt".to_owned()), "{not_ext:?}");
    assert!(!not_ext.contains(&"report.tmp".to_owned()), "{not_ext:?}");
    assert!(!not_ext.contains(&"report.bak".to_owned()), "{not_ext:?}");
    let pure_not_ext = titles(&eng, &store, "-ext:tmp;bak");
    assert!(
        pure_not_ext.contains(&"cache.tmp".to_owned()),
        "negated ext filter must not exclude directories: {pure_not_ext:?}"
    );
    assert!(!pure_not_ext.contains(&"report.tmp".to_owned()));

    // Positive extension filters: multiple separators and leading dot, case-insensitive.
    assert_eq!(titles(&eng, &store, "ext:pdf"), vec!["a.pdf".to_owned()]);
    let imgs = titles(&eng, &store, "ext:png;jpg;.webp");
    assert_eq!(imgs.len(), 3, "{imgs:?}");
    assert!(imgs.contains(&"b.PNG".to_owned()) && imgs.contains(&"d.webp".to_owned()));

    // Type filters and case-insensitive aliases.
    for alias in ["type:dir", "type:folder", "type:DIR", "is:Folder"] {
        let items = eng
            .search(
                &store,
                alias,
                FileCategory::All,
                200,
                &HashMap::new(),
                &AtomicU64::new(1),
                1,
            )
            .unwrap()
            .0;
        assert!(
            items.iter().any(|it| it.title == "cache.tmp"),
            "{alias}: {items:?}"
        );
        assert!(
            items
                .iter()
                .all(|it| it.file_entry.as_ref().is_some_and(|e| e.is_dir)),
            "{alias} returned non-directory entries: {items:?}"
        );
    }
    let files = titles(&eng, &store, "type:file");
    assert!(files.contains(&"app.exe".to_owned()) && !files.contains(&"cache.tmp".to_owned()));
    for (q, expected) in [
        ("type:app", "app.exe"),
        ("type:doc", "a.pdf"),
        ("type:img", "b.PNG"),
        ("type:image", "c.jpg"),
        ("type:video", "h.mp4"),
        ("type:audio", "g.mp3"),
        ("type:code", "e.rs"),
        ("type:archive", "f.zip"),
        ("TYPE:DOC", "a.pdf"),
        ("is:CODE", "e.rs"),
    ] {
        let got = titles(&eng, &store, q);
        assert!(
            got.contains(&expected.to_owned()),
            "{q} should match {expected}: {got:?}"
        );
    }
    assert!(
        titles(&eng, &store, "type:doc")
            .iter()
            .all(|t| t != "b.PNG")
    );

    // `in:` and `path:` filters, including Chinese directory pinyin.
    let mut pinyin_store = IndexStore::new();
    put_dir(&mut pinyin_store, r"C:\Users\Foo\Downloads");
    put_file(
        &mut pinyin_store,
        r"C:\Users\Foo\Downloads",
        "setup.pdf",
        10,
        1_700_000_000,
    );
    put_file(
        &mut pinyin_store,
        r"C:\Users\Foo\Documents",
        "report.docx",
        10,
        1_700_000_000,
    );
    put_dir(&mut pinyin_store, r"D:\下载");
    put_file(
        &mut pinyin_store,
        r"D:\下载",
        "安装包.exe",
        10,
        1_700_000_000,
    );

    let dl = titles(&eng, &pinyin_store, "in:downloads");
    assert!(dl.contains(&"setup.pdf".to_owned()), "{dl:?}");
    assert!(
        !dl.iter().any(|t| t.ends_with(".exe")),
        "exe outside Downloads must not match in:downloads: {dl:?}"
    );
    let pth = titles(&eng, &pinyin_store, r"path:users\foo");
    assert!(
        pth.contains(&"setup.pdf".to_owned()) && pth.contains(&"report.docx".to_owned()),
        "{pth:?}"
    );
    let in_py = titles(&eng, &pinyin_store, "in:xiazai");
    assert!(
        in_py.contains(&"安装包.exe".to_owned()),
        "in:<pinyin> should match 下载 dir: {in_py:?}"
    );
    assert!(
        !in_py.contains(&"setup.pdf".to_owned()),
        "in:xiazai must scope to matching dir: {in_py:?}"
    );
    let in_cjk = titles(&eng, &pinyin_store, "in:下载");
    assert!(in_cjk.contains(&"安装包.exe".to_owned()), "{in_cjk:?}");
    assert!(!in_cjk.contains(&"setup.pdf".to_owned()), "{in_cjk:?}");
}

#[test]
fn phase_b1_glob_patterns_are_case_insensitive() {
    let mut store = IndexStore::new();
    put_file(&mut store, r"D:\code", "Cargo.toml", 10, 1_700_000_000);
    put_file(&mut store, r"D:\code", "CONFIG.TOML", 10, 1_700_000_000);
    put_file(&mut store, r"D:\code", "readme.md", 10, 1_700_000_000);
    put_file(&mut store, r"D:\code", "report_2026.pdf", 10, 1_700_000_000);
    put_file(
        &mut store,
        r"D:\code",
        "REPORT_2024.XLSX",
        10,
        1_700_000_000,
    );
    put_file(
        &mut store,
        r"D:\code",
        "report_20261.xlsx",
        10,
        1_700_000_000,
    );

    let eng = engine_search();
    let tomls = titles(&eng, &store, "*.toml");
    assert_eq!(tomls.len(), 2, "{tomls:?}");
    assert!(tomls.contains(&"Cargo.toml".to_owned()) && tomls.contains(&"CONFIG.TOML".to_owned()));

    let rep = titles(&eng, &store, "report_202?.*");
    assert_eq!(rep.len(), 2, "{rep:?}");
    assert!(
        rep.contains(&"report_2026.pdf".to_owned()) && rep.contains(&"REPORT_2024.XLSX".to_owned())
    );

    // Direct matcher checks (incl. UTF-8 safety on `?`).
    assert!(glob_matches("*.TOML", "Cargo.toml"));
    assert!(glob_matches("报告?终稿.*", "报告一终稿.PDF"));
    assert!(!glob_matches("报告???", "报告终稿"));
}

#[test]
fn phase_b1_modified_filters_with_fixed_clock_and_invalid_mtimes() {
    let mut store = IndexStore::new();
    let today_s = FIXED_DAY_START_S;
    put_file(&mut store, r"D:\d", "today_midnight.txt", 10, today_s);
    put_file(&mut store, r"D:\d", "today_morning.txt", 10, today_s + 3600);
    put_file(&mut store, r"D:\d", "yesterday_late.txt", 10, today_s - 60);
    put_file(
        &mut store,
        r"D:\d",
        "yesterday_early.txt",
        10,
        today_s - 86_400 + 10,
    );
    put_file(
        &mut store,
        r"D:\d",
        "two_days_ago_early.txt",
        10,
        today_s - 2 * 86_400 + 3600,
    );
    put_file(
        &mut store,
        r"D:\d",
        "three_days_ago.txt",
        10,
        FIXED_NOW_MS / 1000 - 3 * 86_400,
    );
    put_file(
        &mut store,
        r"D:\d",
        "ten_days_ago.txt",
        10,
        FIXED_NOW_MS / 1000 - 10 * 86_400,
    );
    put_file(&mut store, r"D:\d", "mzero.txt", 10, 0);
    put_file(&mut store, r"D:\d", "mneg.txt", 10, -42);
    // Distinct filename token shared by all rows for AND queries.
    let _ = &mut store;

    let eng = engine_search();
    let has = |q: &str, name: &str| -> bool {
        ranked_ctx_titles(&eng, &store, q, FileCategory::All, FIXED_NOW_MS)
            .iter()
            .any(|t| t == name)
    };

    assert!(has("dm:today", "today_morning.txt") && has("dm:today", "today_midnight.txt"));
    assert!(!has("dm:today", "yesterday_late.txt"));
    assert!(!has("dm:today", "tomorrow"));
    assert!(
        has("dm:yesterday", "yesterday_late.txt") && has("dm:yesterday", "yesterday_early.txt")
    );
    assert!(!has("dm:yesterday", "today_midnight.txt"));

    assert!(has("dm:7d", "three_days_ago.txt"));
    assert!(!has("dm:7d", "ten_days_ago.txt"));

    // Exact day, strictly after day, strictly before day.
    assert!(has("dm:2026-06-14", "yesterday_late.txt"));
    assert!(!has("dm:2026-06-14", "today_midnight.txt"));
    assert!(has("dm:>2026-06-14", "today_morning.txt"));
    assert!(!has("dm:>2026-06-14", "yesterday_late.txt"));
    assert!(has("dm:<2026-06-14", "two_days_ago_early.txt"));
    assert!(!has("dm:<2026-06-14", "yesterday_early.txt"));
    assert!(!has("dm:<2026-06-14", "yesterday_late.txt"));

    // modified_ts <= 0 never matches date filters.
    for q in [
        "dm:today",
        "dm:yesterday",
        "dm:7d",
        "dm:2026-06-15",
        "dm:>2020-01-01",
        "dm:<2100-01-01",
        "dm:1970",
    ] {
        assert!(!has(q, "mzero.txt"), "{q} must not match modified_ts == 0");
        assert!(!has(q, "mneg.txt"), "{q} must not match modified_ts < 0");
    }

    // Direct DateFilter check on ms/sec tolerance and non-positive timestamps.
    assert!(!DateFilter::Today.matches(0, FIXED_NOW_MS));
    assert!(!DateFilter::Today.matches(-1, FIXED_NOW_MS));
    assert!(DateFilter::Today.matches(today_s + 100, FIXED_NOW_MS));
    assert!(DateFilter::Today.matches(today_s * 1000 + 100_000, FIXED_NOW_MS));
}

#[test]
fn phase_b1_size_filters_compact_usn_missing_meta_and_zero_byte() {
    // Normal store with real sizes and a real 0-byte file.
    let mut normal = IndexStore::new();
    put_file(
        &mut normal,
        r"D:\s",
        "big11m.bin",
        11 * 1024 * 1024,
        1_700_000_000,
    );
    put_file(
        &mut normal,
        r"D:\s",
        "ten_m.bin",
        10 * 1024 * 1024,
        1_700_000_000,
    );
    put_file(
        &mut normal,
        r"D:\s",
        "small100k.bin",
        100 * 1024,
        1_700_000_000,
    );
    put_file(
        &mut normal,
        r"D:\s",
        "edge500k.bin",
        500 * 1024,
        1_700_000_000,
    );
    put_file(&mut normal, r"D:\s", "exact100.bin", 100, 1_700_000_000);
    put_file(&mut normal, r"D:\s", "empty0.bin", 0, 1_700_000_000);

    let eng = engine_search();
    let has = |store: &IndexStore, q: &str, name: &str| -> bool {
        titles(&eng, store, q).iter().any(|t| t == name)
    };

    assert!(has(&normal, "size:>10mb", "big11m.bin"));
    assert!(!has(&normal, "size:>10mb", "ten_m.bin"));
    assert!(has(&normal, "size:<500kb", "small100k.bin"));
    assert!(!has(&normal, "size:<500kb", "edge500k.bin"));
    assert!(has(&normal, "size:100b", "exact100.bin"));
    assert!(!has(&normal, "size:100b", "empty0.bin"));

    // Real 0-byte file in normal store participates normally in comparisons.
    assert!(has(&normal, "size:<1kb", "empty0.bin"));
    assert!(has(&normal, "size:0b", "empty0.bin"));
    assert!(has(&normal, "-size:>1gb", "empty0.bin"));

    // Compact USN store without FileMetaTable (all entries size=0/mtime=0, no lookup).
    let mut compact = IndexStore::new_compact_usn();
    let root = compact.insert_dir(NO_PARENT, r"D:\s", false, false);
    compact.insert_file(
        root,
        "a.bin",
        "bin",
        FileCategory::Other,
        0,
        0,
        false,
        false,
    );
    compact.insert_file(
        root,
        "b.bin",
        "bin",
        FileCategory::Other,
        0,
        0,
        false,
        false,
    );
    assert!(!compact.has_file_lookup());
    assert_eq!(compact.size_bytes(0), 0);
    assert_eq!(compact.modified_ts(0), 0);

    for q in [
        "size:<1kb",
        "size:>1gb",
        "-size:>1gb",
        "size:100b",
        "-size:<1kb",
    ] {
        let got = titles(&eng, &compact, q);
        assert!(
            got.is_empty(),
            "compact USN without meta must not match size filter {q}: {got:?}"
        );
    }
}

#[test]
fn phase_b1_pure_filters_apps_slice_category_counts_and_pagination() {
    let mut store = IndexStore::new();
    for i in 0..23 {
        put_file(
            &mut store,
            r"D:\code",
            &format!("lib_{i:02}.rs"),
            100 + i,
            1_700_000_000,
        );
    }
    for i in 0..3 {
        put_file(
            &mut store,
            r"D:\notes",
            &format!("memo_{i}.md"),
            50,
            1_700_000_000,
        );
    }
    put_dir(&mut store, r"D:\projects");
    put_dir(&mut store, r"D:\archive");

    let mut apps = Vec::new();
    for (name, ext) in [
        ("Visual Studio Code.exe", "exe"),
        ("Visual Code Insider.exe", "exe"),
        ("Notepad Plus.exe", "exe"),
        ("Tools Shortcut.lnk", "lnk"),
    ] {
        let mut e = entry_for(r"D:\Apps", name, false, 2048, 1_700_000_000);
        e.extension = ext.to_owned();
        e.category = FileCategory::App;
        apps.push(e);
    }
    store.replace_apps(apps);

    let eng = engine_search();
    // Pure filter queries return all matches across pages.
    let rs = titles(&eng, &store, "ext:rs");
    assert_eq!(rs.len(), 23, "{rs:?}");
    let folders = titles(&eng, &store, "type:folder");
    assert!(
        folders.contains(&"projects".to_owned()) && folders.contains(&"archive".to_owned()),
        "{folders:?}"
    );

    let (_, counts) = eng
        .search(
            &store,
            "ext:rs",
            FileCategory::Code,
            100,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap();
    assert_eq!(counts.all, 23);
    assert_eq!(counts.code, 23);
    assert_eq!(counts.get(FileCategory::Code), 23);

    // apps_slice(): multi-term, exclusion, type:app, ext: and wildcard.
    let app_multi = titles(&eng, &store, "Visual Insider");
    assert_eq!(
        app_multi,
        vec!["Visual Code Insider.exe".to_owned()],
        "app multi-term AND: {app_multi:?}"
    );
    let app_and = titles(&eng, &store, "Visual Code");
    assert_eq!(
        app_and.len(),
        2,
        "both Visual Code apps contain Visual and Code: {app_and:?}"
    );
    let app_neg = titles(&eng, &store, "type:app Visual Code -Insider");
    assert_eq!(
        app_neg,
        vec!["Visual Studio Code.exe".to_owned()],
        "{app_neg:?}"
    );
    let app_type = titles(&eng, &store, "type:app");
    assert_eq!(app_type.len(), 4, "{app_type:?}");
    let app_exe = titles(&eng, &store, "type:app ext:exe");
    assert_eq!(app_exe.len(), 3, "{app_exe:?}");
    let app_glob = titles(&eng, &store, "*.lnk");
    assert_eq!(
        app_glob,
        vec!["Tools Shortcut.lnk".to_owned()],
        "{app_glob:?}"
    );

    // Paginated advanced search via `after` cursors covers every result exactly once.
    let ctx = std::sync::Arc::new(RankingContext {
        now_ms: FIXED_NOW_MS,
        usage: BTreeMap::new(),
    });
    let mut req = RankedPageRequest {
        query: "type:app | ext:rs".to_owned(),
        category: FileCategory::All,
        page_size: 7,
        context: ctx,
        session_id: 7,
        cursor: None,
    };
    let generation = AtomicU64::new(1);
    let revision = RankedPageRevision::default();
    let mut seen = Vec::new();
    let mut expected_counts = None;
    loop {
        let cand = eng
            .search_ranked_page_in_store(&store, &req, &HashSet::new(), &generation, 1)
            .unwrap();
        if let Some(prev) = &expected_counts {
            assert_eq!(
                &cand.counts, prev,
                "CategoryCounts must be stable across pages"
            );
        } else {
            expected_counts = Some(cand.counts);
        }
        let page = finish_ranked_page(cand, &req, revision);
        for pair in page.items.windows(2) {
            assert!(
                pair[0].score > pair[1].score
                    || (pair[0].score == pair[1].score
                        && result_key(&pair[0]) <= result_key(&pair[1])),
                "page order must be descending score then key"
            );
        }
        seen.extend(page.items.iter().map(result_key));
        req.cursor = page.next_cursor.clone();
        if req.cursor.is_none() {
            break;
        }
        assert!(seen.len() <= 100, "cursor did not advance");
    }
    let mut dedup = seen.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(
        seen.len(),
        dedup.len(),
        "no duplicate items across cursor pages"
    );
    // 23 rs files + 4 apps = 27 items.
    assert_eq!(seen.len(), 27, "{seen:?}");
    assert_eq!(expected_counts.unwrap().all, 27);
}

#[test]
fn phase_b1_advanced_highlights_merge_boundaries_and_skip_negation_filters() {
    fn assert_highlights_valid(title: &str, ranges: &[std::ops::Range<usize>]) {
        for r in ranges {
            assert!(r.start < r.end, "empty range {r:?} for {title}");
            assert!(
                title.is_char_boundary(r.start) && title.is_char_boundary(r.end),
                "non-char-boundary {r:?} in {title}"
            );
            assert!(r.end <= title.len());
        }
        for w in ranges.windows(2) {
            assert!(
                w[0].end < w[1].start,
                "overlapping or adjacent unmerged ranges {ranges:?}"
            );
        }
    }

    let mk = |title: &str| SearchResultItem {
        id: title.to_owned(),
        title: title.to_owned(),
        subtitle: String::new(),
        kind_label: String::new(),
        icon_key: None,
        file_entry: None,
        command_id: None,
        payload: None,
        score: 1_000,
        is_top_row: false,
        source_name: String::new(),
        placement: None,
        secondary_actions: Vec::new(),
    };

    let hits = vec![
        mk("季度报告与草稿汇总.txt"),
        mk("report_2026-final.toml"),
        mk("季度报告pinyin测试.md"),
    ];
    for q in [
        "季度 报告",
        "报告 -草稿",
        "report_202?.* -草稿",
        "*.toml 季度",
    ] {
        let ranges = crate::ranked_title_highlights(q, &hits);
        for (h, r) in hits.iter().zip(&ranges) {
            assert_highlights_valid(&h.title, r);
        }
    }

    // Multi-term merged ranges highlight both Chinese words and exclude negative term `草稿`.
    let r0 = crate::ranked_title_highlights("季度 报告 -草稿", &hits[..1]).remove(0);
    let text: String = r0.iter().map(|r| &hits[0].title[r.clone()]).collect();
    assert!(
        text.contains("季度") && text.contains("报告"),
        "{r0:?} -> {text}"
    );
    assert!(
        !text.contains("草稿"),
        "excluded term must not be highlighted: {text}"
    );

    // Pinyin positive term highlights Chinese title; `ext:` filter and negative term do not.
    let r_py = crate::ranked_title_highlights("jdbg -草稿 ext:pdf", &hits[..1]).remove(0);
    assert!(!r_py.is_empty(), "pinyin term should produce highlights");
    let py_text: String = r_py.iter().map(|r| &hits[0].title[r.clone()]).collect();
    assert!(
        !py_text.contains("草稿") && !py_text.contains("pdf"),
        "{py_text}"
    );

    // Wildcard literal pieces highlighted.
    let r_glob = crate::ranked_title_highlights("report_202?.*", &hits[1..2]).remove(0);
    let g_text: String = r_glob.iter().map(|r| &hits[1].title[r.clone()]).collect();
    assert!(
        g_text.contains("report_202") || g_text.contains("report"),
        "{r_glob:?} -> {g_text}"
    );

    // Pure filter and pure exclusion queries produce no highlight ranges.
    for q in [
        "ext:rs",
        "type:folder",
        "dm:today size:>1mb",
        "-tmp",
        "!tmp -ext:bak",
    ] {
        let ranges = crate::ranked_title_highlights(q, &hits);
        assert_eq!(ranges.len(), hits.len());
        assert!(
            ranges.iter().all(|r| r.is_empty()),
            "{q} must not highlight anything: {ranges:?}"
        );
    }
}

#[test]
fn phase_b1_quoted_phrase_highlights_only_contiguous_literal() {
    let mk = |title: &str| nianova_ext_sdk::SearchResultItem {
        id: title.to_owned(),
        title: title.to_owned(),
        subtitle: String::new(),
        kind_label: String::new(),
        icon_key: None,
        file_entry: None,
        command_id: None,
        payload: None,
        score: 1_000,
        is_top_row: false,
        source_name: String::new(),
        placement: None,
        secondary_actions: Vec::new(),
    };
    let highlighted_texts = |query: &str, title: &str| -> Vec<String> {
        let hits = vec![mk(title)];
        crate::ranked_title_highlights(query, &hits)
            .into_iter()
            .flatten()
            .map(|r| {
                assert!(title.is_char_boundary(r.start) && title.is_char_boundary(r.end));
                title[r].to_owned()
            })
            .collect()
    };

    // Non-contiguous title must not receive fuzzy highlight for a quoted phrase.
    assert_eq!(
        highlighted_texts("\"my report\"", "my report final.txt").join(""),
        "my report"
    );
    assert!(highlighted_texts("\"my report\"", "my big report.txt").is_empty());
    assert!(highlighted_texts("\"my report\"", "report my.txt").is_empty());

    // Chinese quoted phrase highlights contiguous literal only.
    assert_eq!(
        highlighted_texts("\"季度报告\"", "季度报告终稿.docx").join(""),
        "季度报告"
    );
    assert!(highlighted_texts("\"季度报告\"", "季-度-报-告.docx").is_empty());

    // Quoted ASCII term must not trigger pinyin highlight on Chinese title.
    assert!(highlighted_texts("\"jdbg\"", "季度报告.docx").is_empty());
    assert_eq!(
        highlighted_texts("\"jdbg\"", "jdbg-notes.txt").join(""),
        "jdbg"
    );
}

fn assert_ranges_valid(title: &str, ranges: &[std::ops::Range<usize>]) {
    for r in ranges {
        assert!(r.start < r.end && r.end <= title.len());
        assert!(title.is_char_boundary(r.start) && title.is_char_boundary(r.end));
    }
    for w in ranges.windows(2) {
        assert!(w[0].end < w[1].start);
    }
}
