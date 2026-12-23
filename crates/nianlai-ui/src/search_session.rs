use nianlai_ext_sdk::SearchResultItem;
use nianlai_index::browse::{BrowseCursor, SearchRevision};
use nianlai_index::ranked_page::RankedPageCursor;
use nianlai_index::ranking::RankingContext;
use std::sync::Arc;

pub(crate) fn source_changed(previous: SearchRevision, current: SearchRevision) -> bool {
    SearchRevision {
        files: current.files,
        ..previous
    } != current
}

#[derive(Clone)]
pub(crate) enum FullPageCursor {
    Browse(BrowseCursor),
    Ranked(RankedPageCursor),
}

#[derive(Default)]
pub(crate) struct FullSearchSession {
    pending: Option<u64>,
    pub(crate) context: Option<Arc<RankingContext>>,
    pub(crate) session_id: u64,
    pub(crate) failed: bool,
    advance_from: Option<usize>,
    cursor: Option<FullPageCursor>,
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

    pub(crate) fn accept(&mut self, generation: u64, cursor: Option<FullPageCursor>) -> bool {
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
    pub(crate) fn cursor(&self) -> Option<&FullPageCursor> {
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
    let highlights = nianlai_index::ranked_title_highlights(query, &rows);
    rows.into_iter()
        .zip(highlights)
        .map(|(item, ranges)| SearchRow::with_highlights(item, ranges))
        .collect()
}

pub(crate) fn provider_row(query: &str, item: SearchResultItem) -> SearchRow {
    let ranges = if item.is_top_row {
        Vec::new()
    } else {
        nianlai_index::literal_title_highlights(query, &item.title)
    };
    SearchRow::with_highlights(item, ranges)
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

pub(crate) fn result_key(item: &SearchResultItem) -> String {
    item.file_entry.as_ref().map_or_else(
        || item.id.clone(),
        |entry| {
            let path = entry.path.replace('\\', "/");
            #[cfg(windows)]
            return path.to_lowercase();
            #[cfg(not(windows))]
            path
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
        let row = |id: &str| nianlai_ext_sdk::SearchResultItem {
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
        };
        let rows = vec![row("third"), row("selected"), row("first")];
        assert_eq!(selected_index(&rows, Some("selected"), 2), 1);
        assert_eq!(selected_index(&rows, Some("gone"), 9), 2);
    }
}

#[cfg(test)]
mod full_results_tests {
    use super::*;
    use nianlai_ext_sdk::FileCategory;
    use nianlai_index::browse::SearchRevision;

    fn cursor() -> FullPageCursor {
        FullPageCursor::Browse(BrowseCursor {
            revision: SearchRevision::default(),
            category: FileCategory::All,
            last_modified_ts: 1,
            last_path_key: "d:/a.txt".into(),
        })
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
    };
    let row = SearchRow::with_highlights(item.clone(), std::iter::once(6..12).collect::<Vec<_>>());
    assert_eq!(row.item, item);
    assert_eq!(
        row.title_highlights,
        std::iter::once(6..12).collect::<Vec<_>>()
    );
}
