use nianlai_ext_sdk::SearchResultItem;
use nianlai_index::browse::BrowseCursor;

#[derive(Default)]
pub(crate) struct BrowseSession {
    pending: Option<u64>,
    cursor: Option<BrowseCursor>,
}

impl BrowseSession {
    pub(crate) fn begin(&mut self, generation: u64, reset: bool) -> bool {
        if reset {
            self.cursor = None;
        }
        if !reset && (self.pending.is_some() || self.cursor.is_none()) {
            return false;
        }
        self.pending = Some(generation);
        true
    }

    pub(crate) fn accept(&mut self, generation: u64, cursor: Option<BrowseCursor>) -> bool {
        if self.pending != Some(generation) {
            return false;
        }
        self.pending = None;
        self.cursor = cursor;
        true
    }

    pub(crate) fn loading(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn cursor(&self) -> Option<&BrowseCursor> {
        self.cursor.as_ref()
    }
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
    fn browse_ui_rejects_stale_page() {
        let mut session = BrowseSession::default();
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
