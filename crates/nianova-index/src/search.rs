//! Three-tier parallel search engine combining fast ASCII, `ib-pinyin`, and `nucleo-matcher`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use ib_pinyin::matcher::PinyinMatcher;
use ib_pinyin::pinyin::{PinyinData, PinyinNotation};
use nianova_ext_sdk::{FileCategory, SearchResultItem};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use parking_lot::Mutex;
use rayon::prelude::*;

use crate::arena::{
    CategoryCounts, FLAG_HAS_CJK, FileNode, IndexStore, NO_PARENT, has_cjk, is_cjk_char,
};
use crate::exclusion::normalize_dir_key;
use crate::ranking::{
    RankingContext, app_priority_bonus, frequency_bonus, opened_bonus, rank_score, recency_bonus,
};

const SCORE_EXACT_NAME: i64 = 10_000;
const SCORE_EXACT_STEM: i64 = 9_500;
const SCORE_PREFIX_NAME: i64 = 8_500;
const SCORE_PINYIN_EXACT_START: i64 = 8_300;
const SCORE_PINYIN_START: i64 = 8_000;
const SCORE_PINYIN_FULL: i64 = 7_200;
const SCORE_SUBSTRING_NAME: i64 = 6_500;
pub(crate) const SCORE_PINYIN_PARTIAL: i64 = 6_000;
pub(crate) const SCORE_FUZZY_BASE: i64 = 2_000;
const SCORE_PATH_MATCH: i64 = 1_000;
const APP_BONUS: i64 = 150;

const CANCEL_CHECK_INTERVAL: usize = 1024;
/// Upper bound on untruncated file hits cached for prefix-refinement narrowing.
const MAX_REFINEMENT_CACHE_HITS: usize = 65_536;
pub(crate) const PINYIN_NOTATIONS: PinyinNotation =
    PinyinNotation::Ascii.union(PinyinNotation::AsciiFirstLetter);

static PINYIN_DATA: std::sync::LazyLock<PinyinData> =
    std::sync::LazyLock::new(|| PinyinData::new(PINYIN_NOTATIONS));

fn ascii_letters(text: &str) -> u32 {
    text.bytes().fold(0, |bits, b| {
        if b.is_ascii_alphabetic() {
            bits | (1 << (b.to_ascii_lowercase() - b'a'))
        } else {
            bits
        }
    })
}

/// A missing letter can rule out a match. Keep every reading for polyphones.
/// For other Unicode, let the matcher handle case folding and accent normalization.
pub(crate) fn name_letters(name: &str) -> u32 {
    let mut mask = ascii_letters(name);
    if !name.is_ascii() {
        for c in name.chars().filter(|c| !c.is_ascii()) {
            if !crate::arena::is_cjk_char(c) {
                return u32::MAX;
            }
            PINYIN_DATA.get_pinyins_and_for_each(c, |py| {
                mask |= py
                    .notation(PinyinNotation::Ascii)
                    .map_or(u32::MAX, ascii_letters);
            });
        }
    }
    mask
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateRef {
    File(usize),
    App(usize),
}

#[derive(Clone)]
struct Ranked<'a> {
    score: i64,
    name_len: usize,
    name: &'a str,
    source: CandidateRef,
    path_key: Option<String>,
}

impl Ranked<'_> {
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.path_key.cmp(&other.path_key))
            .then_with(|| self.name_len.cmp(&other.name_len))
            .then_with(|| self.name.cmp(other.name))
            .then_with(|| self.source.cmp(&other.source))
    }
}

struct WorstFirst<'a>(Ranked<'a>);

impl PartialEq for WorstFirst<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.cmp_best_first(&other.0) == Ordering::Equal
    }
}

impl Eq for WorstFirst<'_> {}

impl PartialOrd for WorstFirst<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirst<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap, so keep the worst item (greatest in best-first order) on top.
        self.0.cmp_best_first(&other.0)
    }
}

struct TopK<'a> {
    limit: usize,
    heap: BinaryHeap<WorstFirst<'a>>,
}

impl<'a> TopK<'a> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit.min(1_024).saturating_add(1)),
        }
    }

    fn would_accept(&self, score: i64) -> bool {
        if self.limit == 0 {
            return false;
        }
        if self.heap.len() < self.limit {
            return true;
        }
        self.heap.peek().is_none_or(|worst| score >= worst.0.score)
    }

    fn push(&mut self, item: Ranked<'a>) {
        if self.limit == 0 {
            return;
        }
        if self.heap.len() < self.limit {
            self.heap.push(WorstFirst(item));
            return;
        }
        if let Some(worst) = self.heap.peek()
            && item.cmp_best_first(&worst.0) == Ordering::Less
        {
            self.heap.pop();
            self.heap.push(WorstFirst(item));
        }
    }

    fn merge(&mut self, other: Self) {
        for entry in other.heap {
            self.push(entry.0);
        }
    }

    fn into_sorted_vec(self) -> Vec<Ranked<'a>> {
        let mut out: Vec<Ranked<'a>> = self.heap.into_iter().map(|w| w.0).collect();
        out.sort_by(|a, b| a.cmp_best_first(b));
        out
    }
}

struct ChunkAcc<'a> {
    top: TopK<'a>,
    counts: CategoryCounts,
    matched_count: usize,
    matched_indices: Vec<u32>,
}

impl<'a> ChunkAcc<'a> {
    fn new(limit: usize) -> Self {
        Self {
            top: TopK::new(limit),
            counts: CategoryCounts::default(),
            matched_count: 0,
            matched_indices: Vec::new(),
        }
    }

    #[inline]
    fn record_match(&mut self, idx: usize) {
        self.matched_count += 1;
        if self.matched_indices.len() < MAX_REFINEMENT_CACHE_HITS {
            self.matched_indices.push(idx as u32);
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.counts.merge(other.counts);
        self.top.merge(other.top);
        self.matched_count += other.matched_count;
        if self.matched_indices.len() < MAX_REFINEMENT_CACHE_HITS {
            let remaining = MAX_REFINEMENT_CACHE_HITS - self.matched_indices.len();
            self.matched_indices
                .extend(other.matched_indices.into_iter().take(remaining));
        }
        self
    }
}

/// Single-slot cache of untruncated matching file indices from the previous query.
struct RefinementCache {
    store_id: u64,
    store_revision: u64,
    catalog_fingerprint: u64,
    catalog_len: usize,
    query_lower: String,
    /// `FileCategory::All` because `file_indices` covers all categories (matching `counts`).
    category: FileCategory,
    file_indices: Vec<u32>,
}

/// Stateless search runner owning pre-initialized pinyin tables.
pub struct SearchEngine {
    pub(crate) pinyin_data: &'static PinyinData,
    refinement_cache: Mutex<Option<RefinementCache>>,
}

impl Default for SearchEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchEngine {
    /// Creates a search engine with full-pinyin and initial-letter tables preloaded.
    pub fn new() -> Self {
        Self {
            pinyin_data: &PINYIN_DATA,
            refinement_cache: Mutex::new(None),
        }
    }

    /// Releases any cached query-refinement hit set immediately.
    pub fn clear_refinement_cache(&self) {
        *self.refinement_cache.lock() = None;
    }

    /// Searches `store` and returns `(top_items, category_counts)`, or `None` if superseded.
    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        store: &IndexStore,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        cancel_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        self.search_with_scores(store, query, category, limit, mru_boost, cancel_gen, my_gen)
            .map(|(items, counts)| (items.into_iter().map(|(item, _)| item).collect(), counts))
    }

    /// Searches `store` and returns `((top_item, score) list, category_counts)`, or `None` if superseded.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_scores(
        &self,
        store: &IndexStore,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        latest_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        self.search_impl(
            store,
            query,
            category,
            limit,
            mru_boost,
            None,
            &HashSet::new(),
            latest_gen,
            my_gen,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_ranked_with_scores(
        &self,
        store: &IndexStore,
        query: &str,
        category: FileCategory,
        limit: usize,
        context: &RankingContext,
        catalog_paths: &HashSet<String>,
        latest_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        self.search_ranked_inner(
            store,
            query,
            category,
            limit,
            context,
            catalog_paths,
            latest_gen,
            my_gen,
            None,
        )
    }

    pub fn search_ranked_page_in_store(
        &self,
        store: &IndexStore,
        request: &crate::ranked_page::RankedPageRequest,
        catalog_paths: &HashSet<String>,
        latest_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<crate::ranked_page::RankedPageCandidates> {
        let limit = usize::from(request.page_size);
        if limit == 0 || request.page_size > crate::ranked_page::MAX_RANKED_PAGE_SIZE {
            return None;
        }
        if request.query.trim().is_empty() {
            return crate::browse::empty_ranked_page(store, request, catalog_paths, &|| {
                latest_gen.load(AtomicOrdering::Relaxed) != my_gen
            });
        }
        let (items, counts) = self.search_ranked_inner(
            store,
            &request.query,
            request.category,
            limit + 1,
            &request.context,
            catalog_paths,
            latest_gen,
            my_gen,
            request.cursor.as_ref(),
        )?;
        Some(crate::ranked_page::RankedPageCandidates {
            has_more: items.len() > limit,
            counts,
            items: items
                .into_iter()
                .take(limit)
                .map(|(item, _)| item)
                .collect(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn search_ranked_inner(
        &self,
        store: &IndexStore,
        query: &str,
        category: FileCategory,
        limit: usize,
        context: &RankingContext,
        catalog_paths: &HashSet<String>,
        latest_gen: &AtomicU64,
        my_gen: u64,
        after: Option<&crate::ranked_page::RankedPageCursor>,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        let usage = context
            .usage
            .iter()
            .map(|(path, stats)| {
                (
                    normalize_dir_key(path),
                    frequency_bonus(stats.open_count)
                        + opened_bonus(stats.last_opened_at_ms, context.now_ms),
                )
            })
            .collect();
        self.search_impl(
            store,
            query,
            category,
            limit,
            &usage,
            Some(context.now_ms),
            catalog_paths,
            latest_gen,
            my_gen,
            after,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn search_impl(
        &self,
        store: &IndexStore,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        now_ms: Option<i64>,
        catalog_paths: &HashSet<String>,
        latest_gen: &AtomicU64,
        my_gen: u64,
        after: Option<&crate::ranked_page::RankedPageCursor>,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        if latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
            return None;
        }

        let trimmed = query.trim();
        if trimmed.is_empty() {
            // Empty query is idle from refinement's perspective: release cached memory.
            self.clear_refinement_cache();
            return self
                .search_empty_with_scores(store, category, limit, mru_boost, latest_gen, my_gen);
        }

        let query_lower = trimmed.to_lowercase();
        let query_is_ascii = trimmed.is_ascii();
        let query_has_cjk = has_cjk(trimmed);
        let query_has_sep = trimmed.contains('/') || trimmed.contains('\\');
        let query_sep_norm = query_has_sep.then(|| normalize_dir_key(trimmed));

        let store_id = store.id();
        let store_revision = store.revision();
        let catalog_len = catalog_paths.len();
        let catalog_fingerprint = catalog_fingerprint(catalog_paths);
        let cacheable_token = is_refinement_token(trimmed, query_has_sep);
        let candidates_for_scan: Option<Vec<u32>> = {
            let mut slot = self.refinement_cache.lock();
            if let Some(existing) = slot.as_ref()
                && (existing.store_id != store_id || existing.store_revision != store_revision)
            {
                // Store identity or content changed: drop stale cached indices immediately.
                slot.take();
            }
            if cacheable_token {
                slot.as_ref().and_then(|cache| {
                    if cache.query_lower.is_empty()
                        || !query_lower.starts_with(&cache.query_lower)
                        || !(query_is_ascii && cache.query_lower.is_ascii()
                            || query_has_cjk && has_cjk(&cache.query_lower))
                        || !(cache.category == FileCategory::All || cache.category == category)
                        || cache.catalog_len != catalog_len
                        || cache.catalog_fingerprint != catalog_fingerprint
                    {
                        return None;
                    }
                    Some(cache.file_indices.clone())
                })
            } else {
                None
            }
        };

        let pinyin_matcher = (query_is_ascii && !query_has_sep).then(|| {
            PinyinMatcher::builder(query_lower.as_str())
                .pinyin_data(self.pinyin_data)
                .pinyin_notations(PINYIN_NOTATIONS)
                .is_pattern_partial(true)
                .analyze(true)
                .build()
        });

        let fuzzy_atom = (query_is_ascii && !query_has_cjk && !query_has_sep).then(|| {
            Atom::new(
                &query_lower,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            )
        });

        let apps = store.apps_slice();
        let app_files = indexed_app_files(store, catalog_paths);
        let boost_norm = build_normalized_boost_map(mru_boost);
        let file_boosts = indexed_boosts(store, mru_boost);

        // Split path queries at their final separator. Each directory path is
        // already normalized by the arena, so no per-file path assembly is needed.
        let (dir_matches, prefix_matches, leaf_prefix) = if let Some(q) = query_sep_norm.as_deref()
        {
            let split = q.rsplit_once('/');
            let (prefix, leaf) = split.unwrap_or((q, ""));
            let mut complete = vec![false; store.dirs().len()];
            let mut partial = vec![false; complete.len()];
            let mut seen = 0usize;
            let mut walk_cancelled = false;
            store.visit_directory_keys(|key, dir| {
                if seen.is_multiple_of(CANCEL_CHECK_INTERVAL)
                    && latest_gen.load(AtomicOrdering::Relaxed) != my_gen
                {
                    walk_cancelled = true;
                    return false;
                }
                seen += 1;
                let du = dir as usize;
                if du < complete.len() {
                    complete[du] = key.contains(q);
                    partial[du] = split.is_some() && key.trim_end_matches('/').ends_with(prefix);
                }
                true
            });
            if walk_cancelled || latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
                return None;
            }
            (complete, partial, Some(leaf))
        } else {
            let hits = compute_dir_matches(
                store,
                &query_lower,
                query_is_ascii,
                query_has_cjk,
                pinyin_matcher.as_ref(),
                latest_gen,
                my_gen,
            )?;
            (hits, Vec::new(), None)
        };

        let required_letters = if query_is_ascii && !query_has_sep {
            ascii_letters(&query_lower)
        } else {
            0
        };
        let cancelled = AtomicBool::new(false);
        let files = store.files();

        let ctx = SearchFileCtx {
            store,
            dir_matches: &dir_matches,
            prefix_matches: &prefix_matches,
            leaf_prefix,
            query_sep_norm: query_sep_norm.as_deref(),
            query_lower: &query_lower,
            query_is_ascii,
            query_has_cjk,
            pinyin_matcher: pinyin_matcher.as_ref(),
            fuzzy_atom: fuzzy_atom.as_ref(),
            required_letters,
            app_files: &app_files,
            file_boosts: &file_boosts,
            now_ms,
            category,
            after,
            collect_matches: cacheable_token,
        };

        let mut acc = crate::engine::INDEX_RAYON_POOL.install(|| {
            let fold_init = || {
                (
                    ChunkAcc::new(limit),
                    Matcher::new(Config::DEFAULT.match_paths()),
                    Vec::<char>::new(),
                )
            };
            match candidates_for_scan.as_deref() {
                Some(candidate_indices) => candidate_indices
                    .par_chunks(CANCEL_CHECK_INTERVAL)
                    .fold(fold_init, |(mut local, mut nucleo, mut char_buf), chunk| {
                        if cancelled.load(AtomicOrdering::Relaxed)
                            || latest_gen.load(AtomicOrdering::Relaxed) != my_gen
                        {
                            cancelled.store(true, AtomicOrdering::Relaxed);
                            return (local, nucleo, char_buf);
                        }
                        for &u_idx in chunk {
                            let idx = u_idx as usize;
                            if let Some(node) = files.get(idx) {
                                ctx.eval(idx, node, &mut local, &mut nucleo, &mut char_buf);
                            }
                        }
                        (local, nucleo, char_buf)
                    })
                    .map(|(local, _, _)| local)
                    .reduce(|| ChunkAcc::new(limit), ChunkAcc::merge),
                None => files
                    .par_chunks(CANCEL_CHECK_INTERVAL)
                    .enumerate()
                    .fold(
                        fold_init,
                        |(mut local, mut nucleo, mut char_buf), (chunk_idx, chunk)| {
                            if cancelled.load(AtomicOrdering::Relaxed)
                                || latest_gen.load(AtomicOrdering::Relaxed) != my_gen
                            {
                                cancelled.store(true, AtomicOrdering::Relaxed);
                                return (local, nucleo, char_buf);
                            }
                            let base_idx = chunk_idx * CANCEL_CHECK_INTERVAL;
                            for (offset, node) in chunk.iter().enumerate() {
                                ctx.eval(
                                    base_idx + offset,
                                    node,
                                    &mut local,
                                    &mut nucleo,
                                    &mut char_buf,
                                );
                            }
                            (local, nucleo, char_buf)
                        },
                    )
                    .map(|(local, _, _)| local)
                    .reduce(|| ChunkAcc::new(limit), ChunkAcc::merge),
            }
        });

        if cancelled.load(AtomicOrdering::Relaxed)
            || latest_gen.load(AtomicOrdering::Relaxed) != my_gen
        {
            return None;
        }

        // Score launcher apps on the same scale plus a small app bonus.
        let mut nucleo = Matcher::new(Config::DEFAULT.match_paths());
        let mut char_buf = Vec::new();
        for (app_idx, app) in apps.iter().enumerate() {
            if app_idx % CANCEL_CHECK_INTERVAL == 0
                && latest_gen.load(AtomicOrdering::Relaxed) != my_gen
            {
                return None;
            }
            let mut score = score_name(
                app.name(),
                app.file().is_some_and(|entry| entry.is_dir),
                has_cjk(app.name()),
                &query_lower,
                query_is_ascii,
                query_has_cjk,
                pinyin_matcher.as_ref(),
                fuzzy_atom.as_ref(),
                &mut nucleo,
                &mut char_buf,
            );
            if score.is_none()
                && let Some(norm_q) = query_sep_norm.as_deref()
                && app
                    .file()
                    .is_some_and(|entry| normalize_dir_key(&entry.path).contains(norm_q))
            {
                score = Some(SCORE_PATH_MATCH);
            }
            let Some(mut final_score) = score else {
                continue;
            };
            let boost = lookup_boost(mru_boost, &boost_norm, &app.key());
            final_score = if let Some(now) = now_ms {
                rank_score(
                    final_score,
                    boost
                        + app_priority_bonus(true, final_score)
                        + recency_bonus(None, Some(app.activity_ts().max(app.modified_ts())), now),
                )
            } else {
                final_score.saturating_add(APP_BONUS).saturating_add(boost)
            };

            acc.counts.inc(app.category());
            if (category == FileCategory::All || app.category() == category)
                && acc.top.would_accept(final_score)
                && after.is_none_or(|cursor| {
                    final_score < cursor.last_score
                        || (final_score == cursor.last_score && app.key() > cursor.last_key)
                })
            {
                acc.top.push(Ranked {
                    score: final_score,
                    name_len: app.name().chars().count(),
                    name: app.name(),
                    source: CandidateRef::App(app_idx),
                    path_key: now_ms.map(|_| app.key()),
                });
            }
        }

        let items = materialize_ranked_with_scores(store, acc.top.into_sorted_vec());
        let complete = latest_gen.load(AtomicOrdering::Relaxed) == my_gen;
        if complete && cacheable_token {
            let mut slot = self.refinement_cache.lock();
            if acc.matched_count <= MAX_REFINEMENT_CACHE_HITS {
                let mut file_indices = std::mem::take(&mut acc.matched_indices);
                file_indices.sort_unstable();
                *slot = Some(RefinementCache {
                    store_id,
                    store_revision,
                    catalog_fingerprint,
                    catalog_len,
                    query_lower: query_lower.clone(),
                    category: FileCategory::All,
                    file_indices,
                });
            }
        }
        complete.then_some((items, acc.counts))
    }

    fn search_empty_with_scores(
        &self,
        store: &IndexStore,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        latest_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        let mut counts = CategoryCounts::default();
        let mut top = TopK::new(limit);
        let apps = store.apps_slice();
        let app_keys = build_app_key_set(apps);
        let boost_norm = build_normalized_boost_map(mru_boost);

        for (app_idx, app) in apps.iter().enumerate() {
            if app_idx % CANCEL_CHECK_INTERVAL == 0
                && latest_gen.load(AtomicOrdering::Relaxed) != my_gen
            {
                return None;
            }
            let score = APP_BONUS.saturating_add(lookup_boost(mru_boost, &boost_norm, &app.key()));
            counts.inc(app.category());
            if (category == FileCategory::All || app.category() == category)
                && top.would_accept(score)
            {
                top.push(Ranked {
                    score,
                    name_len: app.name().chars().count(),
                    name: app.name(),
                    source: CandidateRef::App(app_idx),
                    path_key: None,
                });
            }
        }

        for (idx, boost) in indexed_boosts(store, mru_boost) {
            if latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
                return None;
            }
            let node = &store.files()[idx];
            let name = store.pool_str(node.name_off, node.name_len);
            let cat = node.category();
            if cat == FileCategory::App {
                let full = store.materialize_path(node.parent, name);
                if app_keys.contains(&normalize_dir_key(&full)) {
                    continue;
                }
            }
            let mut score = boost;
            if cat == FileCategory::App {
                score = score.saturating_add(APP_BONUS);
            }
            counts.inc(cat);
            if (category == FileCategory::All || cat == category) && top.would_accept(score) {
                top.push(Ranked {
                    score,
                    name_len: name.chars().count(),
                    name,
                    source: CandidateRef::File(idx),
                    path_key: None,
                });
            }
        }

        if latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
            return None;
        }
        Some((
            materialize_ranked_with_scores(store, top.into_sorted_vec()),
            counts,
        ))
    }
}

struct SearchFileCtx<'a> {
    store: &'a IndexStore,
    dir_matches: &'a [bool],
    prefix_matches: &'a [bool],
    leaf_prefix: Option<&'a str>,
    query_sep_norm: Option<&'a str>,
    query_lower: &'a str,
    query_is_ascii: bool,
    query_has_cjk: bool,
    pinyin_matcher: Option<&'a PinyinMatcher<'a>>,
    fuzzy_atom: Option<&'a Atom>,
    required_letters: u32,
    app_files: &'a HashSet<usize>,
    file_boosts: &'a HashMap<usize, i64>,
    now_ms: Option<i64>,
    category: FileCategory,
    after: Option<&'a crate::ranked_page::RankedPageCursor>,
    collect_matches: bool,
}

impl<'a> SearchFileCtx<'a> {
    fn eval(
        &'a self,
        idx: usize,
        node: &FileNode,
        acc: &mut ChunkAcc<'a>,
        nucleo: &mut Matcher,
        char_buf: &mut Vec<char>,
    ) {
        if !node.is_alive() || (!self.app_files.is_empty() && self.app_files.contains(&idx)) {
            return;
        }
        let store = self.store;
        let name = store.pool_str(node.name_off, node.name_len);
        let is_dir = node.is_dir();
        let has_cjk_flag = node.has_cjk();
        let dir_hit = node.parent != NO_PARENT && self.dir_matches[node.parent as usize];
        let query_sep_norm = self.query_sep_norm;

        let score = if node.search_letters & self.required_letters != self.required_letters {
            dir_hit.then_some(SCORE_PATH_MATCH)
        } else if let Some(leaf) = self.leaf_prefix {
            (dir_hit
                || (node.parent == NO_PARENT
                    && normalize_dir_key(name).contains(query_sep_norm.unwrap_or_default()))
                || (node.parent != NO_PARENT
                    && self.prefix_matches[node.parent as usize]
                    && name_starts_with_key(name, leaf)))
            .then_some(SCORE_PATH_MATCH)
        } else {
            score_name(
                name,
                is_dir,
                has_cjk_flag,
                self.query_lower,
                self.query_is_ascii,
                self.query_has_cjk,
                self.pinyin_matcher,
                self.fuzzy_atom,
                nucleo,
                char_buf,
            )
            .or_else(|| dir_hit.then_some(SCORE_PATH_MATCH))
        };

        let Some(mut final_score) = score else {
            return;
        };

        if self.collect_matches {
            acc.record_match(idx);
        }

        let boost = self.file_boosts.get(&idx).copied().unwrap_or(0);
        let cat = node.category();
        let is_app = cat == FileCategory::App;
        let modified_ts = store.modified_ts(idx);
        final_score = if let Some(now) = self.now_ms {
            rank_score(
                final_score,
                boost
                    + app_priority_bonus(is_app, final_score)
                    + recency_bonus(store.created_ts(idx), Some(modified_ts), now),
            )
        } else {
            final_score
                .saturating_add(boost)
                .saturating_add(if is_app { APP_BONUS } else { 0 })
        };

        acc.counts.inc(cat);

        if (self.category == FileCategory::All || cat == self.category)
            && acc.top.would_accept(final_score)
            && self
                .after
                .is_none_or(|cursor| final_score <= cursor.last_score)
        {
            let path_key = self
                .now_ms
                .map(|_| normalize_dir_key(&store.materialize_path(node.parent, name)));
            if self.after.is_some_and(|cursor| {
                final_score == cursor.last_score
                    && path_key
                        .as_deref()
                        .is_some_and(|key| key <= cursor.last_key.as_str())
            }) {
                return;
            }
            acc.top.push(Ranked {
                score: final_score,
                name_len: name.chars().count(),
                name,
                source: CandidateRef::File(idx),
                path_key,
            });
        }
    }
}

fn materialize_ranked_with_scores(
    store: &IndexStore,
    ranked: Vec<Ranked<'_>>,
) -> Vec<(SearchResultItem, i64)> {
    let apps = store.apps_slice();
    ranked
        .into_iter()
        .map(|item| {
            let score = item.score;
            let result = match item.source {
                CandidateRef::File(idx) => {
                    let entry = store.materialize_entry(idx);
                    let kind_label = entry.category.label().to_owned();
                    let subtitle = entry.parent_dir.clone();
                    let title = entry.name.clone();
                    let id = format!("file:{}", entry.path);
                    SearchResultItem {
                        id,
                        title,
                        subtitle,
                        kind_label,
                        icon_key: None,
                        file_entry: Some(entry),
                        command_id: None,
                        payload: None,
                        score,
                        is_top_row: false,
                        source_name: "文件索引".to_owned(),
                    }
                }
                CandidateRef::App(idx) => apps[idx].item(score),
            };
            (result, score)
        })
        .collect()
}

fn compute_dir_matches(
    store: &IndexStore,
    query_lower: &str,
    query_is_ascii: bool,
    query_has_cjk: bool,
    pinyin_matcher: Option<&PinyinMatcher<'_>>,
    cancel_gen: &AtomicU64,
    my_gen: u64,
) -> Option<Vec<bool>> {
    let dirs = store.dirs();
    let mut matches = vec![false; dirs.len()];

    for (i, dir) in dirs.iter().enumerate() {
        if i % CANCEL_CHECK_INTERVAL == 0 && cancel_gen.load(AtomicOrdering::Relaxed) != my_gen {
            return None;
        }
        if !dir.alive {
            continue;
        }
        let seg = store.pool_str(dir.name_off, dir.name_len);
        let hit = if query_has_cjk {
            contains_ignore_ascii_case(seg, query_lower)
        } else if query_is_ascii && (dir.flags & FLAG_HAS_CJK) != 0 {
            ascii_find_ignore_case(seg, query_lower).is_some()
                || pinyin_matcher.is_some_and(|pm| pm.is_match(seg))
        } else if query_is_ascii {
            ascii_find_ignore_case(seg, query_lower).is_some()
        } else {
            contains_ignore_ascii_case(seg, query_lower)
        };
        if hit {
            matches[i] = true;
        }
    }

    // Propagate parent directory match downward so path checks inside the file loop are O(1).
    loop {
        let mut changed = false;
        for (i, dir) in dirs.iter().enumerate() {
            if i % CANCEL_CHECK_INTERVAL == 0 && cancel_gen.load(AtomicOrdering::Relaxed) != my_gen
            {
                return None;
            }
            if matches[i] || !dir.alive {
                continue;
            }
            if dir.parent != NO_PARENT && matches[dir.parent as usize] {
                matches[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    Some(matches)
}

#[allow(clippy::too_many_arguments)]
fn score_name(
    name: &str,
    is_dir: bool,
    name_has_cjk: bool,
    query_lower: &str,
    query_is_ascii: bool,
    query_has_cjk: bool,
    pinyin_matcher: Option<&PinyinMatcher<'_>>,
    fuzzy_atom: Option<&Atom>,
    nucleo: &mut Matcher,
    char_buf: &mut Vec<char>,
) -> Option<i64> {
    let stem = if is_dir { name } else { name_stem(name) };

    if query_has_cjk {
        if eq_ignore_ascii_case_or_fallback(name, query_lower) {
            return Some(SCORE_EXACT_NAME);
        }
        if !is_dir && eq_ignore_ascii_case_or_fallback(stem, query_lower) {
            return Some(SCORE_EXACT_STEM);
        }
        if starts_with_ignore_ascii_case_or_fallback(name, query_lower) {
            return Some(SCORE_PREFIX_NAME);
        }
        if let Some(pos) = find_ignore_ascii_case_or_fallback(name, query_lower) {
            return Some(SCORE_SUBSTRING_NAME - (pos.min(200) as i64));
        }
        return None;
    }

    if query_is_ascii {
        let mut best: Option<i64> = None;

        if let Some(direct) = score_ascii_direct(name, stem, is_dir, query_lower) {
            best = Some(direct);
        }

        if name_has_cjk
            && let Some(pm) = pinyin_matcher
            && let Some(m) = pm.find(name)
        {
            let py_score = pinyin_score(m.start(), m.end(), m.is_pattern_partial(), stem.len());
            best = Some(best.map_or(py_score, |cur| cur.max(py_score)));
        }

        if best.is_none()
            && !name_has_cjk
            && query_lower.len() <= name.len()
            && let Some(atom) = fuzzy_atom
        {
            char_buf.clear();
            let haystack = Utf32Str::new(name, char_buf);
            if let Some(raw_score) = atom.score(haystack, nucleo) {
                let fuzzy_score = SCORE_FUZZY_BASE + (raw_score.min(1_999) as i64);
                best = Some(fuzzy_score);
            }
        }

        return best;
    }

    // Non-ASCII, non-CJK query fallback.
    if eq_ignore_ascii_case_or_fallback(name, query_lower) {
        Some(SCORE_EXACT_NAME)
    } else if !is_dir && eq_ignore_ascii_case_or_fallback(stem, query_lower) {
        Some(SCORE_EXACT_STEM)
    } else if starts_with_ignore_ascii_case_or_fallback(name, query_lower) {
        Some(SCORE_PREFIX_NAME)
    } else {
        find_ignore_ascii_case_or_fallback(name, query_lower)
            .map(|pos| SCORE_SUBSTRING_NAME - (pos.min(200) as i64))
    }
}

#[inline]
fn is_refinement_token(trimmed: &str, query_has_sep: bool) -> bool {
    !trimmed.is_empty() && !query_has_sep && !trimmed.chars().any(char::is_whitespace)
}

fn catalog_fingerprint(catalog_paths: &HashSet<String>) -> u64 {
    use std::hash::{Hash, Hasher};

    // Order-independent commutative combination; paired with `catalog_len` in cache.
    catalog_paths.iter().fold(0u64, |acc, path| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        acc.wrapping_add(hasher.finish().rotate_left(23))
    })
}

/// `true` when `haystack.to_lowercase()` would change any non-ASCII character.
/// ASCII-only strings and CJK + lowercase-non-ASCII strings skip straight to the
/// allocation-free ASCII-folding fast path.
#[inline]
fn needs_unicode_lower(haystack: &str) -> bool {
    if haystack.is_ascii() {
        return false;
    }
    haystack.chars().any(|c| {
        if c.is_ascii() || is_cjk_char(c) {
            false
        } else if c.is_uppercase() {
            true
        } else {
            let mut lower = c.to_lowercase();
            lower.next() != Some(c) || lower.next().is_some()
        }
    })
}

/// Equivalent to `haystack.to_lowercase().contains(needle_lower)` for already-lowercase
/// `needle_lower`, without per-entry heap allocation on ASCII/CJK strings.
#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    if needs_unicode_lower(haystack) {
        haystack.to_lowercase().contains(needle_lower)
    } else {
        ascii_find_ignore_case(haystack, needle_lower).is_some()
    }
}

#[inline]
fn eq_ignore_ascii_case_or_fallback(haystack: &str, lower: &str) -> bool {
    if needs_unicode_lower(haystack) {
        haystack.to_lowercase() == lower
    } else {
        haystack.eq_ignore_ascii_case(lower)
    }
}

#[inline]
fn starts_with_ignore_ascii_case_or_fallback(haystack: &str, needle_lower: &str) -> bool {
    if needs_unicode_lower(haystack) {
        haystack.to_lowercase().starts_with(needle_lower)
    } else {
        ascii_starts_with_ignore_case(haystack, needle_lower)
    }
}

/// Byte offset of `needle_lower` inside `haystack`. On the non-allocating fast path
/// ASCII folding preserves byte positions and UTF-8 character boundaries 1:1, so
/// the returned offset is directly valid in `haystack`.
#[inline]
fn find_ignore_ascii_case_or_fallback(haystack: &str, needle_lower: &str) -> Option<usize> {
    if needs_unicode_lower(haystack) {
        haystack.to_lowercase().find(needle_lower).map(|pos| {
            let mut boundary = pos.min(haystack.len());
            while boundary > 0 && !haystack.is_char_boundary(boundary) {
                boundary -= 1;
            }
            boundary
        })
    } else {
        ascii_find_ignore_case(haystack, needle_lower)
    }
}

pub(crate) fn pinyin_score(start: usize, end: usize, partial: bool, stem_len: usize) -> i64 {
    if partial {
        SCORE_PINYIN_PARTIAL - (start.min(200) as i64)
    } else if start == 0 && end == stem_len {
        SCORE_PINYIN_EXACT_START
    } else if start == 0 {
        SCORE_PINYIN_START
    } else {
        SCORE_PINYIN_FULL - (start.min(200) as i64)
    }
}

pub(crate) fn score_ascii_direct(
    name: &str,
    stem: &str,
    is_dir: bool,
    query_lower: &str,
) -> Option<i64> {
    if name.eq_ignore_ascii_case(query_lower) {
        return Some(SCORE_EXACT_NAME);
    }
    if !is_dir && stem.eq_ignore_ascii_case(query_lower) {
        return Some(SCORE_EXACT_STEM);
    }
    if ascii_starts_with_ignore_case(name, query_lower) {
        return Some(SCORE_PREFIX_NAME);
    }
    ascii_find_ignore_case(name, query_lower)
        .map(|pos| SCORE_SUBSTRING_NAME - (pos.min(200) as i64))
}

#[inline]
fn ascii_starts_with_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    h.len() >= n.len() && h[..n.len()].eq_ignore_ascii_case(n)
}

#[inline]
fn ascii_find_ignore_case(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    for i in 0..=limit {
        if h[i].to_ascii_lowercase() == first && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return Some(i);
        }
    }
    None
}

pub(crate) fn name_stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[..idx],
        _ => name,
    }
}

fn build_app_key_set(apps: &[crate::LauncherApp]) -> HashSet<String> {
    apps.iter()
        .filter_map(|app| app.file().map(|entry| normalize_dir_key(&entry.path)))
        .collect()
}

fn build_normalized_boost_map(mru_boost: &HashMap<String, i64>) -> HashMap<String, i64> {
    let mut map: HashMap<String, i64> = HashMap::with_capacity(mru_boost.len());
    for (k, &v) in mru_boost {
        map.entry(normalize_dir_key(k))
            .and_modify(|cur| *cur = (*cur).max(v))
            .or_insert(v);
    }
    map
}

fn lookup_boost(raw: &HashMap<String, i64>, norm: &HashMap<String, i64>, path: &str) -> i64 {
    raw.get(path)
        .copied()
        .or_else(|| norm.get(&normalize_dir_key(path)).copied())
        .unwrap_or(0)
}

pub(crate) fn indexed_boosts(
    store: &IndexStore,
    mru_boost: &HashMap<String, i64>,
) -> HashMap<usize, i64> {
    let mut map: HashMap<usize, i64> = HashMap::new();
    if !store.has_file_lookup() {
        // Compact stores have no `FileLookup`: resolve all MRU paths in one pass over
        // files instead of one linear scan per MRU entry.
        let mut by_key: HashMap<(u32, String), i64> = HashMap::new();
        let mut parent_ids: HashSet<u32> = HashSet::new();
        for (path_str, &boost) in mru_boost {
            if boost == 0 {
                continue;
            }
            if let Some((parent_id, name)) = path_parent_and_name_key(store, path_str) {
                parent_ids.insert(parent_id);
                by_key
                    .entry((parent_id, name))
                    .and_modify(|cur| *cur = (*cur).max(boost))
                    .or_insert(boost);
            }
        }
        if parent_ids.is_empty() {
            return map;
        }
        for (idx, node) in store.files().iter().enumerate() {
            if !node.is_alive() || !parent_ids.contains(&node.parent) {
                continue;
            }
            let name = store.pool_str(node.name_off, node.name_len);
            let key = (node.parent, name.to_lowercase());
            if let Some(&boost) = by_key.get(&key) {
                map.entry(idx)
                    .and_modify(|v| *v = (*v).max(boost))
                    .or_insert(boost);
            }
        }
        return map;
    }
    for (path_str, &boost) in mru_boost {
        if boost == 0 {
            continue;
        }
        if let Some(idx) = indexed_path(store, path_str, true) {
            map.entry(idx)
                .and_modify(|value| *value = (*value).max(boost))
                .or_insert(boost);
        }
    }
    map
}

fn path_parent_and_name_key(store: &IndexStore, path: &str) -> Option<(u32, String)> {
    let path = Path::new(path);
    let name = path.file_name()?.to_string_lossy();
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            store.dir_id_by_path(&normalize_dir_key(&parent.to_string_lossy()))?
        }
        _ => NO_PARENT,
    };
    Some((parent, name.to_lowercase()))
}

pub(crate) fn indexed_app_files(
    store: &IndexStore,
    catalog_paths: &HashSet<String>,
) -> HashSet<usize> {
    if !store.has_file_lookup() {
        let mut keys: HashSet<(u32, String)> = HashSet::new();
        let mut parent_ids: HashSet<u32> = HashSet::new();
        for path in catalog_paths.iter().map(String::as_str).chain(
            store
                .apps_slice()
                .iter()
                .filter_map(|app| app.file().map(|file| file.path.as_str())),
        ) {
            if let Some(key) = path_parent_and_name_key(store, path) {
                parent_ids.insert(key.0);
                keys.insert(key);
            }
        }
        let mut out = HashSet::new();
        if parent_ids.is_empty() {
            return out;
        }
        for (idx, node) in store.files().iter().enumerate() {
            if !node.is_alive() || !parent_ids.contains(&node.parent) {
                continue;
            }
            let name = store.pool_str(node.name_off, node.name_len);
            if keys.contains(&(node.parent, name.to_lowercase())) {
                out.insert(idx);
            }
        }
        return out;
    }
    catalog_paths
        .iter()
        .map(String::as_str)
        .chain(
            store
                .apps_slice()
                .iter()
                .filter_map(|app| app.file().map(|file| file.path.as_str())),
        )
        .filter_map(|path| indexed_path(store, path, false))
        .collect()
}

fn name_starts_with_key(name: &str, key: &str) -> bool {
    if key.is_ascii() {
        ascii_starts_with_ignore_case(name, key)
    } else {
        starts_with_ignore_ascii_case_or_fallback(name, key)
    }
}

fn indexed_path(store: &IndexStore, path: &str, include_folders: bool) -> Option<usize> {
    let path = Path::new(path);
    let name = path.file_name()?.to_string_lossy();
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            store.dir_id_by_path(&normalize_dir_key(&parent.to_string_lossy()))?
        }
        _ => NO_PARENT,
    };
    store.find_file_index(parent, &name, false).or_else(|| {
        if include_folders {
            store.find_file_index(parent, &name, true)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked(score: i64, name: &str) -> Ranked<'_> {
        Ranked {
            score,
            name_len: name.chars().count(),
            name,
            source: CandidateRef::File(0),
            path_key: None,
        }
    }

    #[test]
    fn top_k_would_accept_respects_limit_and_tie_scores() {
        let mut zero = TopK::new(0);
        assert!(!zero.would_accept(i64::MAX));
        zero.push(ranked(100, "a"));
        assert!(zero.into_sorted_vec().is_empty());

        let mut top = TopK::new(2);
        assert!(top.would_accept(10));
        top.push(ranked(10, "beta.txt"));
        assert!(top.would_accept(1));
        top.push(ranked(20, "alpha.txt"));

        assert!(!top.would_accept(9));
        assert!(top.would_accept(10));
        assert!(top.would_accept(11));

        top.push(ranked(10, "a.txt"));
        assert!(!top.would_accept(9));
        top.push(ranked(25, "best.txt"));
        let names: Vec<&str> = top.into_sorted_vec().into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["best.txt", "alpha.txt"]);
    }

    #[test]
    fn top_k_huge_limit_does_not_oom_or_panic() {
        let mut top = TopK::new(usize::MAX);
        top.push(ranked(10, "a.txt"));
        top.push(ranked(20, "b.txt"));
        assert!(top.heap.capacity() <= 1_025);
        assert_eq!(top.into_sorted_vec().len(), 2);

        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        store.insert_file(
            root,
            "sample.txt",
            "txt",
            FileCategory::Document,
            10,
            1,
            false,
            false,
        );
        let engine = SearchEngine::new();
        let cancel = AtomicU64::new(1);
        let mru = HashMap::new();
        let (hits, counts) = engine
            .search_with_scores(
                &store,
                "sample",
                FileCategory::All,
                usize::MAX,
                &mru,
                &cancel,
                1,
            )
            .unwrap();
        assert_eq!(counts.all, 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn indexed_mru_honors_deletion_revival_and_snapshot_reload() {
        let mut store = IndexStore::new();
        let root = std::env::temp_dir();
        let id = store.insert_dir(NO_PARENT, &root.to_string_lossy(), false, false);
        for i in 0..128 {
            store.insert_file(
                id,
                &format!("entry{i}.txt"),
                "txt",
                FileCategory::Document,
                10,
                1,
                false,
                false,
            );
        }
        let saved = store.materialize_entry(9);
        let mru = HashMap::from([
            (saved.path.clone(), i64::MAX),
            (root.join("absent.txt").to_string_lossy().into_owned(), 10),
        ]);
        let engine = SearchEngine::new();
        let generation = AtomicU64::new(1);
        let lookup = |store: &IndexStore| {
            engine
                .search(store, "", FileCategory::All, 10, &mru, &generation, 1)
                .unwrap()
        };
        assert_eq!(lookup(&store).0[0].title, saved.name);
        store.remove_path(Path::new(&saved.path));
        assert_eq!(lookup(&store).1.all, 0);
        store.upsert_entry(&saved);
        assert_eq!(store.len(), 128);
        assert_eq!(lookup(&store).1.all, 1);
        let snapshot = store.export_snapshot().unwrap();
        store.clear();
        assert_eq!(lookup(&store).1.all, 0);
        store.load_snapshot(snapshot).unwrap();
        assert_eq!(lookup(&store).0[0].title, saved.name);
        assert_eq!(
            engine
                .search(&store, "entry9", FileCategory::All, 1, &mru, &generation, 1)
                .unwrap()
                .0[0]
                .score,
            i64::MAX
        );
    }

    #[test]
    fn separator_query_matches_parent_and_leaf_boundaries() {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, "work", false, false);
        let docs = store.insert_dir(root, "docs", false, false);
        store.insert_file(
            docs,
            "sample.txt",
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
        store.insert_file(
            root,
            "sample.txt",
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
        let engine = SearchEngine::new();
        for query in ["work/docs", r"ork\docs\sam", "docs/sample", "work//docs/"] {
            let (hits, counts) = engine
                .search(
                    &store,
                    query,
                    FileCategory::All,
                    5,
                    &HashMap::new(),
                    &AtomicU64::new(1),
                    1,
                )
                .unwrap();
            assert_eq!(counts.all, 1, "query {query}");
            assert_eq!(hits[0].score, SCORE_PATH_MATCH);
        }
    }
}
