//! Three-tier parallel search engine combining fast ASCII, `ib-pinyin`, and `nucleo-matcher`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use ib_pinyin::matcher::PinyinMatcher;
use ib_pinyin::pinyin::{PinyinData, PinyinNotation};
use nianlai_ext_sdk::{FileCategory, FileEntry, SearchResultItem};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::prelude::*;

use crate::arena::{CategoryCounts, FLAG_HAS_CJK, FLAG_IS_DIR, IndexStore, NO_PARENT, has_cjk};
use crate::exclusion::normalize_dir_key;

const SCORE_EXACT_NAME: i64 = 10_000;
const SCORE_EXACT_STEM: i64 = 9_500;
const SCORE_PREFIX_NAME: i64 = 8_500;
const SCORE_PINYIN_EXACT_START: i64 = 8_300;
const SCORE_PINYIN_START: i64 = 8_000;
const SCORE_PINYIN_FULL: i64 = 7_200;
const SCORE_SUBSTRING_NAME: i64 = 6_500;
const SCORE_PINYIN_PARTIAL: i64 = 6_000;
const SCORE_FUZZY_BASE: i64 = 2_000;
const SCORE_PATH_MATCH: i64 = 1_000;
const APP_BONUS: i64 = 150;

const CANCEL_CHECK_INTERVAL: usize = 1024;
const PINYIN_NOTATIONS: PinyinNotation = PinyinNotation::Ascii.union(PinyinNotation::AsciiFirstLetter);

#[derive(Clone)]
enum CandidateRef {
    File(usize),
    App(usize),
}

#[derive(Clone)]
struct Ranked {
    score: i64,
    name_len: usize,
    name: String,
    source: CandidateRef,
}

impl Ranked {
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.name_len.cmp(&other.name_len))
            .then_with(|| self.name.cmp(&other.name))
    }
}

struct WorstFirst(Ranked);

impl PartialEq for WorstFirst {
    fn eq(&self, other: &Self) -> bool {
        self.0.cmp_best_first(&other.0) == Ordering::Equal
    }
}

impl Eq for WorstFirst {}

impl PartialOrd for WorstFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap, so keep the worst item (greatest in best-first order) on top.
        self.0.cmp_best_first(&other.0)
    }
}

struct TopK {
    limit: usize,
    heap: BinaryHeap<WorstFirst>,
}

impl TopK {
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

    fn push(&mut self, item: Ranked) {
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

    fn into_sorted_vec(self) -> Vec<Ranked> {
        let mut out: Vec<Ranked> = self.heap.into_iter().map(|w| w.0).collect();
        out.sort_by(|a, b| a.cmp_best_first(b));
        out
    }
}

struct ChunkAcc {
    top: TopK,
    counts: CategoryCounts,
}

impl ChunkAcc {
    fn new(limit: usize) -> Self {
        Self {
            top: TopK::new(limit),
            counts: CategoryCounts::default(),
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.counts.merge(other.counts);
        self.top.merge(other.top);
        self
    }
}

/// Stateless search runner owning pre-initialized pinyin tables.
pub struct SearchEngine {
    pinyin_data: PinyinData,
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
            pinyin_data: PinyinData::new(PINYIN_NOTATIONS),
        }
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
        if latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
            return None;
        }

        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.search_empty_with_scores(
                store, category, limit, mru_boost, latest_gen, my_gen,
            );
        }

        let query_lower = trimmed.to_lowercase();
        let query_is_ascii = trimmed.is_ascii();
        let query_has_cjk = has_cjk(trimmed);
        let query_has_sep = trimmed.contains('/') || trimmed.contains('\\');
        let query_sep_norm = query_has_sep.then(|| normalize_dir_key(trimmed));

        let pinyin_matcher = query_is_ascii.then(|| {
            PinyinMatcher::builder(query_lower.as_str())
                .pinyin_data(&self.pinyin_data)
                .pinyin_notations(PINYIN_NOTATIONS)
                .is_pattern_partial(true)
                .analyze(true)
                .build()
        });

        let fuzzy_atom = (query_is_ascii && !query_has_cjk).then(|| {
            Atom::new(
                &query_lower,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            )
        });

        let apps = store.apps_slice();
        let app_keys = build_app_key_set(apps);
        let boost_norm = build_normalized_boost_map(mru_boost);
        let boost_by_dir = build_boost_by_dir(store, mru_boost);

        let dir_matches = compute_dir_matches(
            store,
            &query_lower,
            query_is_ascii,
            query_has_cjk,
            pinyin_matcher.as_ref(),
            latest_gen,
            my_gen,
        )?;

        let cancelled = AtomicBool::new(false);
        let files = store.files();

        let mut acc = files
            .par_chunks(CANCEL_CHECK_INTERVAL)
            .enumerate()
            .fold(
                || (ChunkAcc::new(limit), Matcher::new(Config::DEFAULT.match_paths()), Vec::<char>::new()),
                |(mut local, mut nucleo, mut char_buf), (chunk_idx, chunk)| {
                    if cancelled.load(AtomicOrdering::Relaxed)
                        || latest_gen.load(AtomicOrdering::Relaxed) != my_gen
                    {
                        cancelled.store(true, AtomicOrdering::Relaxed);
                        return (local, nucleo, char_buf);
                    }

                    let base_idx = chunk_idx * CANCEL_CHECK_INTERVAL;

                    for (offset, node) in chunk.iter().enumerate() {
                        if !node.alive {
                            continue;
                        }
                        let idx = base_idx + offset;
                        let name = store.pool_str(node.name_off, node.name_len);
                        let is_dir = (node.flags & FLAG_IS_DIR) != 0;
                        let has_cjk_flag = (node.flags & FLAG_HAS_CJK) != 0;
                        let dir_hit = node.parent != NO_PARENT && dir_matches[node.parent as usize];

                        let mut score = score_name(
                            name,
                            is_dir,
                            has_cjk_flag,
                            &query_lower,
                            query_is_ascii,
                            query_has_cjk,
                            pinyin_matcher.as_ref(),
                            fuzzy_atom.as_ref(),
                            &mut nucleo,
                            &mut char_buf,
                        );

                        if score.is_none() {
                            if dir_hit {
                                score = Some(SCORE_PATH_MATCH);
                            } else if let Some(norm_q) = query_sep_norm.as_deref() {
                                let full_path = store.materialize_path(node.parent, name);
                                if normalize_dir_key(&full_path).contains(norm_q) {
                                    score = Some(SCORE_PATH_MATCH);
                                }
                            }
                        }

                        let Some(mut final_score) = score else {
                            continue;
                        };

                        if node.category == FileCategory::App && !app_keys.is_empty() {
                            let full_path = store.materialize_path(node.parent, name);
                            if app_keys.contains(&normalize_dir_key(&full_path)) {
                                continue;
                            }
                        }

                        if !boost_by_dir.is_empty()
                            && let Some(entries) = boost_by_dir.get(&node.parent)
                        {
                            let name_norm = normalize_name_key(name);
                            if let Some((_, boost)) = entries.iter().find(|(k, _)| *k == name_norm) {
                                final_score += *boost;
                            }
                        }

                        if node.category == FileCategory::App {
                            final_score += APP_BONUS;
                        }

                        local.counts.inc(node.category);

                        if (category == FileCategory::All || node.category == category)
                            && local.top.would_accept(final_score)
                        {
                            local.top.push(Ranked {
                                score: final_score,
                                name_len: name.chars().count(),
                                name: name.to_owned(),
                                source: CandidateRef::File(idx),
                            });
                        }
                    }

                    (local, nucleo, char_buf)
                },
            )
            .map(|(local, _, _)| local)
            .reduce(|| ChunkAcc::new(limit), ChunkAcc::merge);

        if cancelled.load(AtomicOrdering::Relaxed)
            || latest_gen.load(AtomicOrdering::Relaxed) != my_gen
        {
            return None;
        }

        // Score launcher apps on the same scale plus a small app bonus.
        let mut nucleo = Matcher::new(Config::DEFAULT.match_paths());
        let mut char_buf = Vec::new();
        for (app_idx, app) in apps.iter().enumerate() {
            let mut score = score_name(
                &app.name,
                app.is_dir,
                has_cjk(&app.name),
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
                && normalize_dir_key(&app.path).contains(norm_q)
            {
                score = Some(SCORE_PATH_MATCH);
            }
            let Some(mut final_score) = score else {
                continue;
            };
            final_score += APP_BONUS;
            final_score += lookup_boost(mru_boost, &boost_norm, &app.path);

            acc.counts.inc(app.category);
            if (category == FileCategory::All || app.category == category)
                && acc.top.would_accept(final_score)
            {
                acc.top.push(Ranked {
                    score: final_score,
                    name_len: app.name.chars().count(),
                    name: app.name.clone(),
                    source: CandidateRef::App(app_idx),
                });
            }
        }

        let items = materialize_ranked_with_scores(store, acc.top.into_sorted_vec());
        Some((items, acc.counts))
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
            let score = APP_BONUS + lookup_boost(mru_boost, &boost_norm, &app.path);
            counts.inc(app.category);
            if (category == FileCategory::All || app.category == category)
                && top.would_accept(score)
            {
                top.push(Ranked {
                    score,
                    name_len: app.name.chars().count(),
                    name: app.name.clone(),
                    source: CandidateRef::App(app_idx),
                });
            }
        }

        if !mru_boost.is_empty() {
            let boost_by_dir = build_boost_by_dir(store, mru_boost);
            if !boost_by_dir.is_empty() {
                for (idx, node) in store.files().iter().enumerate() {
                    if idx % CANCEL_CHECK_INTERVAL == 0
                        && latest_gen.load(AtomicOrdering::Relaxed) != my_gen
                    {
                        return None;
                    }
                    if !node.alive {
                        continue;
                    }
                    let Some(entries) = boost_by_dir.get(&node.parent) else {
                        continue;
                    };
                    let name = store.pool_str(node.name_off, node.name_len);
                    let name_norm = normalize_name_key(name);
                    let Some((_, boost)) = entries.iter().find(|(k, _)| *k == name_norm) else {
                        continue;
                    };
                    if node.category == FileCategory::App {
                        let full = store.materialize_path(node.parent, name);
                        if app_keys.contains(&normalize_dir_key(&full)) {
                            continue;
                        }
                    }
                    let mut score = *boost;
                    if node.category == FileCategory::App {
                        score += APP_BONUS;
                    }
                    counts.inc(node.category);
                    if (category == FileCategory::All || node.category == category)
                        && top.would_accept(score)
                    {
                        top.push(Ranked {
                            score,
                            name_len: name.chars().count(),
                            name: name.to_owned(),
                            source: CandidateRef::File(idx),
                        });
                    }
                }
            }
        }

        if latest_gen.load(AtomicOrdering::Relaxed) != my_gen {
            return None;
        }
        Some((materialize_ranked_with_scores(store, top.into_sorted_vec()), counts))
    }
}

fn materialize_ranked_with_scores(
    store: &IndexStore,
    ranked: Vec<Ranked>,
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
                CandidateRef::App(idx) => {
                    let entry: FileEntry = apps[idx].clone();
                    let kind_label = entry.category.label().to_owned();
                    let subtitle = entry.parent_dir.clone();
                    let title = entry.name.clone();
                    let id = format!("app:{}", entry.path);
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
                        source_name: "应用".to_owned(),
                    }
                }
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
            seg.to_lowercase().contains(query_lower)
        } else if query_is_ascii && (dir.flags & FLAG_HAS_CJK) != 0 {
            ascii_find_ignore_case(seg, query_lower).is_some()
                || pinyin_matcher.is_some_and(|pm| pm.is_match(seg))
        } else if query_is_ascii {
            ascii_find_ignore_case(seg, query_lower).is_some()
        } else {
            seg.to_lowercase().contains(query_lower)
        };
        if hit {
            matches[i] = true;
        }
    }

    // Propagate parent directory match downward so path checks inside the file loop are O(1).
    loop {
        let mut changed = false;
        for (i, dir) in dirs.iter().enumerate() {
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
        let name_lower = name.to_lowercase();
        if name_lower == query_lower {
            return Some(SCORE_EXACT_NAME);
        }
        if !is_dir && stem.to_lowercase() == query_lower {
            return Some(SCORE_EXACT_STEM);
        }
        if name_lower.starts_with(query_lower) {
            return Some(SCORE_PREFIX_NAME);
        }
        if let Some(pos) = name_lower.find(query_lower) {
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
            let py_score = if m.is_pattern_partial() {
                SCORE_PINYIN_PARTIAL - (m.start().min(200) as i64)
            } else if m.start() == 0 && m.end() == stem.len() {
                SCORE_PINYIN_EXACT_START
            } else if m.start() == 0 {
                SCORE_PINYIN_START
            } else {
                SCORE_PINYIN_FULL - (m.start().min(200) as i64)
            };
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
    let name_lower = name.to_lowercase();
    if name_lower == query_lower {
        Some(SCORE_EXACT_NAME)
    } else if !is_dir && stem.to_lowercase() == query_lower {
        Some(SCORE_EXACT_STEM)
    } else if name_lower.starts_with(query_lower) {
        Some(SCORE_PREFIX_NAME)
    } else {
        name_lower
            .find(query_lower)
            .map(|pos| SCORE_SUBSTRING_NAME - (pos.min(200) as i64))
    }
}

fn score_ascii_direct(name: &str, stem: &str, is_dir: bool, query_lower: &str) -> Option<i64> {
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

fn name_stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[..idx],
        _ => name,
    }
}

fn build_app_key_set(apps: &[FileEntry]) -> HashSet<String> {
    apps.iter().map(|a| normalize_dir_key(&a.path)).collect()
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

fn lookup_boost(
    raw: &HashMap<String, i64>,
    norm: &HashMap<String, i64>,
    path: &str,
) -> i64 {
    raw.get(path)
        .copied()
        .or_else(|| norm.get(&normalize_dir_key(path)).copied())
        .unwrap_or(0)
}

fn build_boost_by_dir(
    store: &IndexStore,
    mru_boost: &HashMap<String, i64>,
) -> HashMap<u32, Vec<(String, i64)>> {
    let mut map: HashMap<u32, Vec<(String, i64)>> = HashMap::new();
    for (path_str, &boost) in mru_boost {
        if boost == 0 {
            continue;
        }
        let path = Path::new(path_str);
        let Some(file_name) = path.file_name().map(|s| s.to_string_lossy()) else {
            continue;
        };
        let parent_id = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                let key = normalize_dir_key(&parent.to_string_lossy());
                match store.dir_id_by_path(&key) {
                    Some(id) => id,
                    None => continue,
                }
            }
            _ => NO_PARENT,
        };
        map.entry(parent_id)
            .or_default()
            .push((normalize_name_key(file_name.as_ref()), boost));
    }
    map
}

#[inline]
fn normalize_name_key(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked(score: i64, name: &str) -> Ranked {
        Ranked {
            score,
            name_len: name.chars().count(),
            name: name.to_owned(),
            source: CandidateRef::File(0),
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
        let names: Vec<String> = top.into_sorted_vec().into_iter().map(|r| r.name).collect();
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
        store.insert_file(root, "sample.txt", "txt", FileCategory::Document, 10, 1, false, false);
        let engine = SearchEngine::new();
        let cancel = AtomicU64::new(1);
        let mru = HashMap::new();
        let (hits, counts) = engine
            .search_with_scores(&store, "sample", FileCategory::All, usize::MAX, &mru, &cancel, 1)
            .unwrap();
        assert_eq!(counts.all, 1);
        assert_eq!(hits.len(), 1);
    }
}
