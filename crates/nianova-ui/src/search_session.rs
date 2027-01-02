use nianova_ext_sdk::{FileCategory, SearchResultItem, SearchResultPlacement};
use nianova_index::browse::SearchRevision;
use nianova_index::ranked_page::RankedPageCursor;
use nianova_index::ranking::RankingContext;
use std::cmp::Reverse;
use std::sync::Arc;
use std::time::Duration;

/// Minimum interval between result publishes before the entrance transition may replay.
pub(crate) const RESULTS_TRANSITION_MIN_INTERVAL: Duration = Duration::from_millis(160);

/// Pure throttle decision for the search results entrance transition.
///
/// Replays only when the list transitions from empty to non-empty or the query/category context
/// changes, and the time elapsed since the last publish is at least 160 ms (`None` = first publish
/// after reset is always eligible). Rapid consecutive typing below 160 ms never replays it.
pub(crate) fn should_animate_results_transition(
    was_empty: bool,
    context_changed: bool,
    elapsed_since_last: Option<Duration>,
) -> bool {
    (was_empty || context_changed)
        && elapsed_since_last.is_none_or(|elapsed| elapsed >= RESULTS_TRANSITION_MIN_INTERVAL)
}

pub(crate) fn source_changed(previous: SearchRevision, current: SearchRevision) -> bool {
    SearchRevision {
        files: current.files,
        ..previous
    } != current
}

/// Ordinary index data changes only warrant a requery while awaiting the first results.
pub(crate) fn should_auto_research_on_index_status(
    structural_change: bool,
    data_changed: bool,
    awaiting_first_results: bool,
) -> bool {
    structural_change || (data_changed && awaiting_first_results)
}

#[derive(Default)]
pub(crate) struct FullSearchSession {
    pending: Option<u64>,
    pub(crate) context: Option<Arc<RankingContext>>,
    pub(crate) session_id: u64,
    pub(crate) failed: bool,
    advance_from: Option<usize>,
    cursor: Option<RankedPageCursor>,
}

impl FullSearchSession {
    pub(crate) fn begin(&mut self, generation: u64, reset: bool) -> bool {
        if reset {
            self.cursor = None;
            self.context = None;
            self.advance_from = None;
            self.session_id = generation;
        }
        if !reset && (self.pending.is_some() || self.cursor.is_none()) {
            return false;
        }
        self.failed = false;
        self.pending = Some(generation);
        true
    }

    pub(crate) fn accept(&mut self, generation: u64, cursor: Option<RankedPageCursor>) -> bool {
        if self.pending != Some(generation) {
            return false;
        }
        self.pending = None;
        self.cursor = cursor;
        true
    }

    pub(crate) fn should_prefetch(&self, visible_end: usize, loaded: usize) -> bool {
        !self.failed
            && self.cursor.is_some()
            && !self.loading()
            && visible_end.saturating_add(20) >= loaded
    }

    pub(crate) fn advance_from(&mut self, selection: usize) {
        self.advance_from = Some(selection);
    }

    pub(crate) fn take_advance(&mut self, selection: usize, loaded: usize) -> Option<usize> {
        (self.advance_from.take() == Some(selection) && selection + 1 < loaded)
            .then_some(selection + 1)
    }

    pub(crate) fn loading(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn cursor(&self) -> Option<&RankedPageCursor> {
        self.cursor.as_ref()
    }
}

#[derive(Clone)]
pub(crate) struct SearchRow {
    pub(crate) item: SearchResultItem,
    pub(crate) title_highlights: Vec<std::ops::Range<usize>>,
}

impl SearchRow {
    pub(crate) fn with_highlights(
        item: SearchResultItem,
        title_highlights: Vec<std::ops::Range<usize>>,
    ) -> Self {
        Self {
            item,
            title_highlights,
        }
    }
}

pub(crate) fn indexed_rows(query: &str, rows: Vec<SearchResultItem>) -> Vec<SearchRow> {
    let highlights = nianova_index::ranked_title_highlights(query, &rows);
    rows.into_iter()
        .zip(highlights)
        .map(|(item, ranges)| SearchRow::with_highlights(item, ranges))
        .collect()
}

pub(crate) fn provider_row(query: &str, item: SearchResultItem) -> SearchRow {
    let ranges = if item.is_top_row {
        Vec::new()
    } else {
        nianova_index::literal_title_highlights(query, &item.title)
    };
    SearchRow::with_highlights(item, ranges)
}

pub(crate) fn ranked_provider_rows(query: &str, items: Vec<SearchResultItem>) -> Vec<SearchRow> {
    let highlights = nianova_index::ranked_title_highlights(query, &items);
    items
        .into_iter()
        .zip(highlights)
        .map(|(item, ranges)| SearchRow::with_highlights(item, ranges))
        .collect()
}

/// Effective placement bucket for merging provider results with indexed rows.
pub(crate) fn effective_placement(item: &SearchResultItem) -> SearchResultPlacement {
    match item.placement {
        Some(placement) => placement,
        None if item.is_top_row => SearchResultPlacement::Top,
        None => SearchResultPlacement::Ranked,
    }
}

pub(crate) struct ProviderGroups {
    pub(crate) top: Vec<SearchRow>,
    pub(crate) ranked: Vec<SearchRow>,
    pub(crate) bottom: Vec<SearchRow>,
}

pub(crate) fn collect_provider_groups(query: &str, items: Vec<SearchResultItem>) -> ProviderGroups {
    let mut top_items = Vec::new();
    let mut ranked_items = Vec::new();
    let mut bottom_items = Vec::new();
    for item in items {
        match effective_placement(&item) {
            SearchResultPlacement::Top => top_items.push(item),
            SearchResultPlacement::Ranked => ranked_items.push(item),
            SearchResultPlacement::Bottom => bottom_items.push(item),
        }
    }
    ProviderGroups {
        top: top_items
            .into_iter()
            .map(|item| provider_row(query, item))
            .collect(),
        ranked: ranked_provider_rows(query, ranked_items),
        bottom: bottom_items
            .into_iter()
            .map(|item| provider_row(query, item))
            .collect(),
    }
}

/// Merges provider Ranked rows with local indexed rows by `score` descending (stable).
pub(crate) fn merge_ranked_by_score(
    provider_ranked: Vec<SearchRow>,
    index_rows: Vec<SearchRow>,
) -> Vec<SearchRow> {
    if provider_ranked.is_empty() {
        return index_rows;
    }
    let mut merged = Vec::with_capacity(provider_ranked.len() + index_rows.len());
    merged.extend(provider_ranked);
    merged.extend(index_rows);
    merged.sort_by_key(|row| Reverse(row.item.score));
    merged
}

/// Assembles quick-search results: `Top + Ranked` capped to `limit - bottom.len()` followed by `bottom`.
pub(crate) fn assemble_quick_results(
    top: Vec<SearchRow>,
    ranked: Vec<SearchRow>,
    bottom: Vec<SearchRow>,
    limit: usize,
) -> Vec<SearchRow> {
    let mut body = Vec::with_capacity(top.len() + ranked.len() + bottom.len());
    body.extend(top);
    body.extend(ranked);
    body.truncate(limit.saturating_sub(bottom.len()));
    body.extend(bottom);
    body
}

/// Removes trailing `Bottom` rows from a previously published list before appending a continuation page.
pub(crate) fn strip_trailing_bottom_rows(rows: &mut Vec<SearchRow>) {
    while rows
        .last()
        .is_some_and(|row| effective_placement(&row.item) == SearchResultPlacement::Bottom)
    {
        rows.pop();
    }
}

pub(crate) fn selected_row_index(
    rows: &[SearchRow],
    previous: Option<&str>,
    fallback: usize,
) -> usize {
    previous
        .and_then(|previous| {
            rows.iter()
                .position(|row| result_key(&row.item) == previous)
        })
        .unwrap_or_else(|| fallback.min(rows.len().saturating_sub(1)))
}

/// Returns `Some(index)` to keep the current selection when the incoming rows belong to the
/// same query/category context as the published non-empty results; otherwise returns `None`
/// to force selecting the first row and scrolling back to the top.
pub(crate) fn resolve_selected_row_index(
    rows: &[SearchRow],
    previous: Option<&str>,
    fallback: usize,
    published_context: Option<(&str, FileCategory)>,
    next_query: &str,
    next_category: FileCategory,
) -> Option<usize> {
    let (published_query, published_category) = published_context?;
    if published_query == next_query.trim() && published_category == next_category {
        Some(selected_row_index(rows, previous, fallback))
    } else {
        None
    }
}

pub(crate) fn result_key(item: &SearchResultItem) -> String {
    item.file_entry.as_ref().map_or_else(
        || item.id.clone(),
        |entry| {
            let path = entry.path.replace('\\', "/");
            path.to_lowercase()
        },
    )
}

#[cfg(test)]
pub(crate) fn selected_index(
    rows: &[SearchResultItem],
    previous: Option<&str>,
    fallback: usize,
) -> usize {
    previous
        .and_then(|previous| rows.iter().position(|item| result_key(item) == previous))
        .unwrap_or_else(|| fallback.min(rows.len().saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_transition_min_interval_is_160ms() {
        assert_eq!(RESULTS_TRANSITION_MIN_INTERVAL, Duration::from_millis(160));
    }

    #[test]
    fn results_transition_from_empty_respects_throttle() {
        for context_changed in [false, true] {
            assert!(should_animate_results_transition(
                true,
                context_changed,
                None
            ));
            for ms in [160, 161, 500, 2_000] {
                assert!(
                    should_animate_results_transition(
                        true,
                        context_changed,
                        Some(Duration::from_millis(ms)),
                    ),
                    "was_empty=true context_changed={context_changed} elapsed={ms}ms must animate"
                );
            }
            for ms in [0, 1, 50, 80, 159] {
                assert!(
                    !should_animate_results_transition(
                        true,
                        context_changed,
                        Some(Duration::from_millis(ms)),
                    ),
                    "was_empty=true context_changed={context_changed} elapsed={ms}ms is below min interval and must throttle"
                );
            }
        }
    }

    #[test]
    fn results_transition_context_change_respects_throttle() {
        for ms in [
            None,
            Some(Duration::from_millis(160)),
            Some(Duration::from_millis(161)),
            Some(Duration::from_millis(500)),
        ] {
            assert!(
                should_animate_results_transition(false, true, ms),
                "was_empty=false context_changed=true elapsed={ms:?} must animate"
            );
        }
        for elapsed_ms in [0, 1, 80, 159] {
            assert!(
                !should_animate_results_transition(
                    false,
                    true,
                    Some(Duration::from_millis(elapsed_ms)),
                ),
                "was_empty=false context_changed=true elapsed={elapsed_ms}ms must throttle"
            );
        }
    }

    #[test]
    fn results_transition_same_context_never_animates() {
        for elapsed in [
            None,
            Some(Duration::ZERO),
            Some(Duration::from_millis(80)),
            Some(Duration::from_millis(159)),
            Some(Duration::from_millis(160)),
            Some(Duration::from_millis(10_000)),
        ] {
            assert!(
                !should_animate_results_transition(false, false, elapsed),
                "same-context background refresh elapsed={elapsed:?} must stay silent"
            );
        }
    }

    #[test]
    fn full_results_refresh_on_source_changes_even_with_unchanged_counts() {
        let revision = SearchRevision::default();
        assert!(!source_changed(
            revision,
            SearchRevision {
                files: 7,
                ..revision
            }
        ));
        for changed in [
            SearchRevision {
                apps: 1,
                ..revision
            },
            SearchRevision {
                session: 1,
                ..revision
            },
            SearchRevision {
                config: 1,
                ..revision
            },
            SearchRevision {
                volumes: 1,
                ..revision
            },
        ] {
            assert!(source_changed(revision, changed));
        }
    }

    #[test]
    fn browse_ui_rejects_stale_page() {
        let mut session = FullSearchSession::default();
        session.begin(1, true);
        assert!(!session.begin(2, false));
        session.begin(3, true);
        assert!(!session.accept(1, None));
        assert!(session.accept(3, None));
        assert!(!session.loading());
    }

    #[test]
    fn browse_ui_preserves_selected_path() {
        let row = |id: &str| nianova_ext_sdk::SearchResultItem {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            kind_label: String::new(),
            icon_key: None,
            file_entry: None,
            command_id: None,
            payload: None,
            score: 0,
            is_top_row: false,
            source_name: String::new(),
            placement: None,
            secondary_actions: Vec::new(),
        };
        let rows = vec![row("third"), row("selected"), row("first")];
        assert_eq!(selected_index(&rows, Some("selected"), 2), 1);
        assert_eq!(selected_index(&rows, Some("gone"), 9), 2);
    }

    fn search_row(id: &str) -> SearchRow {
        SearchRow::with_highlights(
            nianova_ext_sdk::SearchResultItem {
                id: id.into(),
                title: id.into(),
                subtitle: String::new(),
                kind_label: String::new(),
                icon_key: None,
                file_entry: None,
                command_id: None,
                payload: None,
                score: 0,
                is_top_row: false,
                source_name: String::new(),
                placement: None,
                secondary_actions: Vec::new(),
            },
            Vec::new(),
        )
    }

    fn rows_with_target_at(target: &str, position: usize, len: usize) -> Vec<SearchRow> {
        assert!(position < len);
        (0..len)
            .map(|idx| {
                if idx == position {
                    search_row(target)
                } else {
                    search_row(&format!("other-{idx}"))
                }
            })
            .collect()
    }

    #[test]
    fn resolve_selection_resets_instead_of_jumping_to_reordered_app() {
        // Regression: empty query published `app_a` at row 0; typing `"foo"` moved `app_a`
        // to rank 14/42. Tracking the old key alone jumped selection deep into the list.
        for position in [14usize, 42usize] {
            let incoming = rows_with_target_at("app_a", position, 64);
            // Legacy tracking helper alone would return the deep index.
            assert_eq!(
                selected_row_index(&incoming, Some("app_a"), 0),
                position,
                "precondition: legacy key tracking would jump to rank {position}"
            );
            assert_eq!(
                resolve_selected_row_index(
                    &incoming,
                    Some("app_a"),
                    0,
                    Some(("", FileCategory::All)),
                    "foo",
                    FileCategory::All,
                ),
                None,
                "query change must reset selection (target at {position}) instead of jumping"
            );
        }

        // Clearing a keyword back to empty query must also reset, never reuse fallback.
        let empty_results = rows_with_target_at("app_a", 0, 30);
        assert_eq!(
            resolve_selected_row_index(
                &empty_results,
                Some("app_a"),
                12,
                Some(("foo", FileCategory::All)),
                "",
                FileCategory::All,
            ),
            None
        );
    }

    #[test]
    fn resolve_selection_distinguishes_trim_equivalence_from_query_edits() {
        let rows = rows_with_target_at("target", 5, 20);

        // Leading/trailing whitespace differences are the same normalized query.
        assert_eq!(
            resolve_selected_row_index(
                &rows,
                Some("target"),
                5,
                Some(("foo", FileCategory::All)),
                " foo ",
                FileCategory::All,
            ),
            Some(5)
        );

        // Genuine query edits, including shrinking `"fo" -> "f"` or clearing `"fo" -> ""`.
        for (published, next) in [("f", "fo"), ("fo", "f"), ("fo", ""), ("foo", "foobar")] {
            assert_eq!(
                resolve_selected_row_index(
                    &rows,
                    Some("target"),
                    0,
                    Some((published, FileCategory::All)),
                    next,
                    FileCategory::All,
                ),
                None,
                "query edit {published:?} -> {next:?} must reset selection"
            );
        }
    }

    #[test]
    fn resolve_selection_resets_when_category_changes() {
        let rows = rows_with_target_at("target", 0, 10);
        for (published_cat, next_cat) in [
            (FileCategory::All, FileCategory::Document),
            (FileCategory::Document, FileCategory::All),
        ] {
            assert_eq!(
                resolve_selected_row_index(
                    &rows,
                    Some("target"),
                    0,
                    Some(("foo", published_cat)),
                    "foo",
                    next_cat,
                ),
                None,
                "category change {published_cat:?} -> {next_cat:?} must reset even for identical query"
            );
        }
    }

    #[test]
    fn resolve_selection_ignores_stale_fallback_without_published_context() {
        let rows = rows_with_target_at("target", 7, 20);
        assert_eq!(
            resolve_selected_row_index(&rows, Some("target"), 17, None, "", FileCategory::All,),
            None,
            "first load / after hide() must never fall back to stale fallback index"
        );
    }

    #[test]
    fn resolve_selection_tracks_key_or_clamps_fallback_in_same_context() {
        let rows = rows_with_target_at("target", 7, 20);
        let ctx = Some(("foo", FileCategory::Document));

        // Background refresh / scan poll / Quick<->Full switch: key moved, follow new index.
        assert_eq!(
            resolve_selected_row_index(
                &rows,
                Some("target"),
                0,
                ctx,
                "foo",
                FileCategory::Document,
            ),
            Some(7)
        );

        // Previous item disappeared: clamp fallback to list bounds.
        assert_eq!(
            resolve_selected_row_index(
                &rows,
                Some("vanished"),
                3,
                ctx,
                " foo ",
                FileCategory::Document,
            ),
            Some(3)
        );
        assert_eq!(
            resolve_selected_row_index(
                &rows,
                Some("vanished"),
                50,
                ctx,
                "foo",
                FileCategory::Document,
            ),
            Some(19)
        );
        assert_eq!(
            resolve_selected_row_index(&rows, None, 4, ctx, "foo", FileCategory::Document,),
            Some(4)
        );

        // Empty incoming list clamps fallback to 0 safely.
        assert_eq!(
            resolve_selected_row_index(&[], Some("target"), 8, ctx, "foo", FileCategory::Document,),
            Some(0)
        );
    }
}

#[cfg(test)]
mod index_status_tests {
    use super::*;

    #[test]
    fn index_status_requery_covers_all_flag_combinations() {
        for (structural_change, data_changed, awaiting_first_results, expected) in [
            (false, false, false, false),
            (false, false, true, false),
            (false, true, false, false),
            (false, true, true, true),
            (true, false, false, true),
            (true, false, true, true),
            (true, true, false, true),
            (true, true, true, true),
        ] {
            assert_eq!(
                should_auto_research_on_index_status(
                    structural_change,
                    data_changed,
                    awaiting_first_results
                ),
                expected,
                "structural={structural_change}, data={data_changed}, awaiting={awaiting_first_results}"
            );
        }
    }

    #[test]
    fn source_revisions_distinguish_file_updates_from_structural_changes() {
        let previous = SearchRevision::default();
        let files_only = SearchRevision {
            files: 1,
            ..previous
        };
        assert!(!source_changed(previous, files_only));
        assert!(!should_auto_research_on_index_status(
            source_changed(previous, files_only),
            true,
            false
        ));

        for (field, current) in [
            (
                "config",
                SearchRevision {
                    config: 1,
                    ..previous
                },
            ),
            (
                "volumes",
                SearchRevision {
                    volumes: 1,
                    ..previous
                },
            ),
            (
                "session",
                SearchRevision {
                    session: 1,
                    ..previous
                },
            ),
            (
                "apps",
                SearchRevision {
                    apps: 1,
                    ..previous
                },
            ),
        ] {
            assert!(source_changed(previous, current), "{field}");
            assert!(
                should_auto_research_on_index_status(
                    source_changed(previous, current),
                    false,
                    false
                ),
                "{field}"
            );
        }
    }
}

#[cfg(test)]
mod full_results_tests {
    use super::*;
    use nianova_ext_sdk::FileCategory;

    fn cursor() -> RankedPageCursor {
        RankedPageCursor {
            revision: Default::default(),
            category: FileCategory::All,
            query: String::new(),
            session_id: 1,
            last_score: 1,
            last_key: "d:/a.txt".into(),
        }
    }

    #[test]
    fn full_results_prefetches_only_at_tail_and_stops_at_eof() {
        let mut session = FullSearchSession::default();
        assert!(session.begin(1, true));
        assert!(session.accept(1, Some(cursor())));
        assert!(!session.should_prefetch(79, 100));
        assert!(session.should_prefetch(80, 100));
        assert!(session.begin(2, false));
        assert!(!session.should_prefetch(100, 100));
        assert!(session.accept(2, None));
        assert!(!session.should_prefetch(100, 100));
    }

    #[test]
    fn full_results_reject_late_page_and_preserve_selection() {
        let mut session = FullSearchSession::default();
        assert!(session.begin(1, true));
        assert!(session.accept(1, Some(cursor())));
        assert!(session.begin(2, false));
        assert!(session.begin(3, true));
        assert!(!session.accept(2, None));
        assert!(session.accept(3, Some(cursor())));
    }

    #[test]
    fn full_results_keyboard_crosses_page_and_keeps_provider_once() {
        let mut session = FullSearchSession::default();
        assert!(session.begin(1, true));
        assert!(session.accept(1, Some(cursor())));
        session.advance_from(99);
        assert!(session.begin(2, false));
        assert!(session.accept(2, None));
        assert_eq!(session.take_advance(99, 110), Some(100));
        assert_eq!(session.take_advance(99, 110), None);
    }
}

#[cfg(test)]
#[test]
fn highlighted_search_row_preserves_title_and_actions() {
    let item = SearchResultItem {
        id: "provider-row".into(),
        title: "Budget预算".into(),
        subtitle: String::new(),
        kind_label: String::new(),
        icon_key: None,
        file_entry: None,
        command_id: Some("test.open".into()),
        payload: Some("payload".into()),
        score: 1,
        is_top_row: true,
        source_name: "test".into(),
        placement: None,
        secondary_actions: Vec::new(),
    };
    let row = SearchRow::with_highlights(item.clone(), std::iter::once(6..12).collect::<Vec<_>>());
    assert_eq!(row.item, item);
    assert_eq!(
        row.title_highlights,
        std::iter::once(6..12).collect::<Vec<_>>()
    );
}
