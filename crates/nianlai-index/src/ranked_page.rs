//! Bounded, deterministic pages over the existing ranked file search.

use crate::{
    CategoryCounts,
    browse::{BrowseError, SearchRevision},
    exclusion::normalize_dir_key,
    ranking::RankingContext,
};
use nianlai_ext_sdk::{FileCategory, SearchResultItem};
use std::{cmp::Reverse, sync::Arc};

pub const MAX_RANKED_PAGE_SIZE: u16 = 100;

#[derive(Clone)]
pub struct RankedPageRequest {
    pub query: String,
    pub category: FileCategory,
    pub page_size: u16,
    pub context: Arc<RankingContext>,
    pub session_id: u64,
    pub cursor: Option<RankedPageCursor>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RankedPageRevision {
    pub client: SearchRevision,
    pub service: Option<SearchRevision>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RankedPageCursor {
    pub query: String,
    pub category: FileCategory,
    pub session_id: u64,
    pub revision: RankedPageRevision,
    pub last_score: i64,
    pub last_key: String,
}

pub struct RankedPage {
    pub items: Vec<SearchResultItem>,
    pub counts: CategoryCounts,
    pub next_cursor: Option<RankedPageCursor>,
    pub revision: RankedPageRevision,
}

pub struct RankedPageCandidates {
    pub items: Vec<SearchResultItem>,
    pub counts: CategoryCounts,
    pub has_more: bool,
}

pub fn validate_ranked_page(
    request: &RankedPageRequest,
    revision: RankedPageRevision,
) -> Result<(), BrowseError> {
    if !(1..=MAX_RANKED_PAGE_SIZE).contains(&request.page_size)
        || request.query.trim().is_empty()
        || request.query.len() > 4096
        || request.query.contains('\0')
    {
        return Err(BrowseError::Unavailable("无效的搜索分页请求".into()));
    }
    if let Some(cursor) = &request.cursor
        && (cursor.revision != revision
            || cursor.session_id != request.session_id
            || cursor.category != request.category
            || cursor.query != request.query
            || cursor.last_key.is_empty()
            || cursor.last_key.len() > 32_768
            || cursor.last_key.contains('\0'))
    {
        return Err(BrowseError::CursorInvalid);
    }
    Ok(())
}

pub fn result_key(item: &SearchResultItem) -> String {
    match &item.file_entry {
        Some(entry) => normalize_dir_key(&entry.path),
        None => item.id.clone(),
    }
}

pub fn merge_ranked_candidates(
    candidates: Vec<RankedPageCandidates>,
    page_size: u16,
) -> RankedPageCandidates {
    let mut counts = CategoryCounts::default();
    let mut items = Vec::new();
    let mut has_more = false;
    for candidate in candidates {
        counts.merge(candidate.counts);
        has_more |= candidate.has_more;
        items.extend(candidate.items);
    }
    items.sort_by_cached_key(|item| (Reverse(item.score), result_key(item)));
    let limit = usize::from(page_size);
    has_more |= items.len() > limit;
    items.truncate(limit);
    RankedPageCandidates {
        items,
        counts,
        has_more,
    }
}

pub fn finish_ranked_page(
    candidates: RankedPageCandidates,
    request: &RankedPageRequest,
    revision: RankedPageRevision,
) -> RankedPage {
    let next_cursor = candidates
        .items
        .last()
        .filter(|_| candidates.has_more)
        .map(|item| RankedPageCursor {
            query: request.query.clone(),
            category: request.category,
            session_id: request.session_id,
            revision,
            last_score: item.score,
            last_key: result_key(item),
        });
    RankedPage {
        items: candidates.items,
        counts: candidates.counts,
        next_cursor,
        revision,
    }
}
