//! Phase B2 acceptance tests for the three-bucket (Top / Ranked / Bottom) UI merge.

use nianova_ext_sdk::{FileCategory, SearchResultItem, SearchResultPlacement};

use crate::search_session::{
    SearchRow, assemble_quick_results, collect_provider_groups, effective_placement, indexed_rows,
    merge_ranked_by_score, provider_row, ranked_provider_rows, selected_row_index,
    strip_trailing_bottom_rows,
};

fn item(
    id: &str,
    title: &str,
    score: i64,
    placement: Option<SearchResultPlacement>,
    legacy_top: bool,
) -> SearchResultItem {
    SearchResultItem {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: String::new(),
        kind_label: String::new(),
        icon_key: None,
        file_entry: None,
        command_id: None,
        payload: None,
        score,
        is_top_row: legacy_top,
        source_name: "test".into(),
        placement,
        secondary_actions: Vec::new(),
    }
}

fn ids(rows: &[SearchRow]) -> Vec<&str> {
    rows.iter().map(|r| r.item.id.as_str()).collect()
}

#[test]
fn three_section_effective_placement_and_collect_groups() {
    assert_eq!(
        effective_placement(&item("a", "a", 1, Some(SearchResultPlacement::Top), false)),
        SearchResultPlacement::Top
    );
    assert_eq!(
        effective_placement(&item("b", "b", 1, None, true)),
        SearchResultPlacement::Top,
        "legacy is_top_row == true must be treated as Top when placement is None"
    );
    assert_eq!(
        effective_placement(&item(
            "c",
            "c",
            1,
            Some(SearchResultPlacement::Ranked),
            true
        )),
        SearchResultPlacement::Ranked,
        "explicit placement wins over legacy is_top_row"
    );
    assert_eq!(
        effective_placement(&item("d", "d", 1, None, false)),
        SearchResultPlacement::Ranked
    );
    assert_eq!(
        effective_placement(&item(
            "e",
            "e",
            1,
            Some(SearchResultPlacement::Bottom),
            true
        )),
        SearchResultPlacement::Bottom
    );

    let groups = collect_provider_groups(
        "季度报告",
        vec![
            item(
                "top1",
                "季度报告 置顶1",
                100,
                Some(SearchResultPlacement::Top),
                false,
            ),
            item(
                "bottom1",
                "季度报告 网页搜索1",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
            item("legacy-top", "= 季度报告 计算", 999, None, true),
            item(
                "ranked1",
                "季度报告.docx",
                6000,
                Some(SearchResultPlacement::Ranked),
                false,
            ),
            item("ranked-none", "季度报告.pptx", 7000, None, false),
            item(
                "bottom2",
                "季度报告 网页搜索2",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
        ],
    );
    assert_eq!(ids(&groups.top), vec!["top1", "legacy-top"]);
    assert_eq!(ids(&groups.ranked), vec!["ranked1", "ranked-none"]);
    assert_eq!(ids(&groups.bottom), vec!["bottom1", "bottom2"]);
}

#[test]
fn three_section_ranked_merge_stable_score_desc_and_highlights() {
    // Chinese highlight on Ranked provider rows and local index rows.
    let provider = ranked_provider_rows(
        "季度报告",
        vec![
            item(
                "p1",
                "季度报告模板.pdf",
                9000,
                Some(SearchResultPlacement::Ranked),
                false,
            ),
            item(
                "p2",
                "季度报告旧版.docx",
                5000,
                Some(SearchResultPlacement::Ranked),
                false,
            ),
            item(
                "p3",
                "季度报告终稿.pptx",
                5000,
                Some(SearchResultPlacement::Ranked),
                false,
            ),
        ],
    );
    assert!(provider.iter().all(|r| !r.title_highlights.is_empty()));
    assert!(!provider[0].title_highlights.is_empty());
    for r in provider[0]
        .title_highlights
        .iter()
        .map(|r| &provider[0].item.title[r.clone()])
    {
        assert!(
            r.contains("季度报告"),
            "highlighted slice must contain query: {r}"
        );
    }

    // Pinyin query on Chinese title produces highlight ranges on Ranked provider rows.
    let py = ranked_provider_rows(
        "jdbg",
        vec![item(
            "py1",
            "季度报告.docx",
            6000,
            Some(SearchResultPlacement::Ranked),
            false,
        )],
    );
    assert!(
        !py[0].title_highlights.is_empty(),
        "pinyin query must highlight Chinese title"
    );

    // Local index rows merge with provider Ranked rows by score desc (stable ties).
    let local = vec![
        SearchRow::with_highlights(
            item("i1", "local1.txt", 7000, None, false),
            std::iter::once(0..5).collect(),
        ),
        SearchRow::with_highlights(item("i2", "local2.txt", 5000, None, false), Vec::new()),
    ];
    let merged = merge_ranked_by_score(provider, local);
    assert_eq!(ids(&merged), vec!["p1", "i1", "p2", "p3", "i2"]);
    let scores: Vec<i64> = merged.iter().map(|r| r.item.score).collect();
    assert_eq!(scores, vec![9000, 7000, 5000, 5000, 5000]);
    assert!(
        merged
            .windows(2)
            .all(|w| w[0].item.score >= w[1].item.score)
    );

    // Provider groups order end-to-end with a realistic Chinese query.
    let groups = collect_provider_groups(
        "季度报告",
        vec![
            item(
                "b",
                "在 Google 搜索 季度报告",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
            item(
                "r1",
                "季度报告.pdf",
                4000,
                Some(SearchResultPlacement::Ranked),
                false,
            ),
            item("t", "= 1+1", 0, Some(SearchResultPlacement::Top), false),
        ],
    );
    let local_rows = indexed_rows(
        "季度报告",
        vec![item("local", "季度报告汇总.xlsx", 8000, None, false)],
    );
    let ranked = merge_ranked_by_score(groups.ranked, local_rows);
    let quick = assemble_quick_results(groups.top, ranked, groups.bottom, 50);
    assert_eq!(ids(&quick), vec!["t", "local", "r1", "b"]);
}

#[test]
fn quick_results_truncation_preserves_all_bottom_rows() {
    let top: Vec<SearchRow> = (0..5)
        .map(|i| {
            provider_row(
                "q",
                item(
                    &format!("t{i}"),
                    "top",
                    9000,
                    Some(SearchResultPlacement::Top),
                    false,
                ),
            )
        })
        .collect();
    let ranked: Vec<SearchRow> = (0..60)
        .map(|i| {
            SearchRow::with_highlights(
                item(&format!("r{i:02}"), "ranked", 8000 - i, None, false),
                Vec::new(),
            )
        })
        .collect();
    let bottom: Vec<SearchRow> = (0..3)
        .map(|i| {
            provider_row(
                "q",
                item(
                    &format!("b{i}"),
                    "bottom",
                    9000,
                    Some(SearchResultPlacement::Bottom),
                    false,
                ),
            )
        })
        .collect();

    let out = assemble_quick_results(top.clone(), ranked, bottom.clone(), 50);
    assert_eq!(out.len(), 50);
    assert_eq!(&ids(&out[..5]), &ids(&top));
    for (idx, row) in out.iter().enumerate().skip(5).take(42) {
        assert_eq!(row.item.id, format!("r{:02}", idx - 5));
    }
    assert_eq!(
        &ids(&out[47..]),
        &["b0", "b1", "b2"],
        "Bottom items must survive truncation intact"
    );

    // Even when bottom alone exceeds limit, bottom rows are never truncated away.
    let extreme = assemble_quick_results(top, Vec::new(), bottom, 2);
    assert_eq!(ids(&extreme), vec!["b0", "b1", "b2"]);

    // Under limit: natural order Top + Ranked + Bottom without drops.
    let under = assemble_quick_results(
        vec![provider_row(
            "q",
            item("t0", "t", 1, Some(SearchResultPlacement::Top), false),
        )],
        vec![SearchRow::with_highlights(
            item("r0", "r", 1, None, false),
            Vec::new(),
        )],
        vec![provider_row(
            "q",
            item("b0", "b", 1, Some(SearchResultPlacement::Bottom), false),
        )],
        50,
    );
    assert_eq!(ids(&under), vec!["t0", "r0", "b0"]);
}

#[test]
fn strip_trailing_bottom_rows_prevents_duplicate_stacking_on_continuation() {
    let mut rows = vec![
        SearchRow::with_highlights(item("r0", "r0", 8000, None, false), Vec::new()),
        provider_row(
            "q",
            item("t0", "t0", 0, Some(SearchResultPlacement::Top), false),
        ),
        provider_row(
            "q",
            item("b0", "b0", 9000, Some(SearchResultPlacement::Bottom), false),
        ),
        provider_row(
            "q",
            item("b1", "b1", 9000, Some(SearchResultPlacement::Bottom), false),
        ),
    ];
    strip_trailing_bottom_rows(&mut rows);
    assert_eq!(ids(&rows), vec!["r0", "t0"]);

    // Only trailing Bottom rows are stripped; Bottom sandwiched above a Ranked row stays.
    let mut mid = vec![
        provider_row(
            "q",
            item("b0", "b0", 9000, Some(SearchResultPlacement::Bottom), false),
        ),
        SearchRow::with_highlights(item("r1", "r1", 8000, None, false), Vec::new()),
    ];
    strip_trailing_bottom_rows(&mut mid);
    assert_eq!(ids(&mid), vec!["b0", "r1"]);

    // Full page 1 -> continuation page 2 flow: old Bottom replaced by page2 ranked + new Bottom.
    let mut full = assemble_quick_results(
        vec![provider_row(
            "q",
            item("t0", "t0", 0, Some(SearchResultPlacement::Top), false),
        )],
        (0..10)
            .map(|i| {
                SearchRow::with_highlights(
                    item(&format!("p1_{i}"), "p1", 100, None, false),
                    Vec::new(),
                )
            })
            .collect(),
        vec![provider_row(
            "q",
            item(
                "web0",
                "web0",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
        )],
        50,
    );
    assert_eq!(full.last().unwrap().item.id, "web0");

    strip_trailing_bottom_rows(&mut full);
    assert!(full.iter().all(|r| r.item.id != "web0"));
    full.extend((0..5).map(|i| {
        SearchRow::with_highlights(item(&format!("p2_{i}"), "p2", 50, None, false), Vec::new())
    }));
    full.push(provider_row(
        "q",
        item(
            "web0",
            "web0",
            9000,
            Some(SearchResultPlacement::Bottom),
            false,
        ),
    ));

    assert_eq!(
        full.iter().filter(|r| r.item.id == "web0").count(),
        1,
        "Bottom row must appear exactly once after continuation"
    );
    assert_eq!(full.last().unwrap().item.id, "web0");
    assert_eq!(full[10].item.id, "p1_9");
    assert_eq!(full[11].item.id, "p2_0");
}

#[test]
fn only_bottom_items_places_jump_row_at_index_zero() {
    let bottom = vec![
        provider_row(
            "g: rust",
            item(
                "web-g",
                "使用 Google 搜索",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
        ),
        provider_row(
            "g: rust",
            item(
                "web-b",
                "在 Bing 搜索",
                9000,
                Some(SearchResultPlacement::Bottom),
                false,
            ),
        ),
    ];
    let rows = assemble_quick_results(Vec::new(), Vec::new(), bottom, 50);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].item.id, "web-g");
    assert_eq!(
        effective_placement(&rows[0].item),
        SearchResultPlacement::Bottom
    );
    assert_eq!(selected_row_index(&rows, None, 0), 0);

    let groups = collect_provider_groups(
        "g: rust",
        vec![item(
            "web-g",
            "使用 Google 搜索",
            9000,
            Some(SearchResultPlacement::Bottom),
            false,
        )],
    );
    let only = assemble_quick_results(groups.top, groups.ranked, groups.bottom, 50);
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].item.id, "web-g");
    assert_eq!(selected_row_index(&only, None, 0), 0);

    // FileCategory import sanity.
    assert_eq!(FileCategory::All.label(), "全部");
}
