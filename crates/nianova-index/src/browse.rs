//! Bounded empty-query ranking and keyset pagination over the current arena.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};

use nianova_ext_sdk::{FileCategory, FileEntry, SearchResultItem};
use serde::{Deserialize, Serialize};

use crate::arena::{CategoryCounts, IndexStore};
use crate::exclusion::normalize_dir_key;
use crate::ranked_page::{RankedPageCandidates, RankedPageRequest};
use crate::ranking::{DAY_MS, RankingContext, frequency_bonus, opened_bonus};
use crate::search::{SearchSource, indexed_app_files, indexed_boosts};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRevision {
    pub session: u64,
    pub files: u64,
    pub apps: u64,
    pub config: u64,
    pub volumes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseCursor {
    pub revision: SearchRevision,
    pub category: FileCategory,
    pub last_modified_ts: i64,
    pub last_path_key: String,
}

#[derive(Clone, Debug)]
pub struct BrowseRequest {
    pub category: FileCategory,
    pub page_size: u16,
    pub cursor: Option<BrowseCursor>,
}

pub struct BrowsePage {
    pub items: Vec<SearchResultItem>,
    pub counts: CategoryCounts,
    pub next_cursor: Option<BrowseCursor>,
    pub revision: SearchRevision,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrowseError {
    CursorInvalid,
    Cancelled,
    Unavailable(String),
}

#[derive(Clone, Copy)]
enum Candidate {
    File(usize, usize),
    App(usize, usize),
}

struct Ranked {
    score: i64,
    key: String,
    row: Candidate,
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        (Reverse(self.score), &self.key).cmp(&(Reverse(other.score), &other.key))
    }
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ranked {}

fn keep(heap: &mut BinaryHeap<Ranked>, limit: usize, candidate: Ranked) {
    if heap.len() < limit || heap.peek().is_some_and(|last| &candidate < last) {
        if heap.len() == limit {
            heap.pop();
        }
        heap.push(candidate);
    }
}

/// Fetches a page using a bounded heap. The caller holds read guards for all sources.
pub fn browse_stores(
    stores: &[&IndexStore],
    req: &BrowseRequest,
    revision: SearchRevision,
    cancelled: &impl Fn() -> bool,
) -> Result<BrowsePage, BrowseError> {
    browse_stores_filtered(stores, req, revision, &HashSet::new(), cancelled)
}

pub fn browse_stores_filtered(
    stores: &[&IndexStore],
    req: &BrowseRequest,
    revision: SearchRevision,
    catalog_paths: &HashSet<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<BrowsePage, BrowseError> {
    let sources: Vec<&dyn SearchSource> = stores.iter().map(|s| *s as &dyn SearchSource).collect();
    browse_sources_filtered(&sources, req, revision, catalog_paths, cancelled)
}

pub(crate) fn browse_sources(
    sources: &[&dyn SearchSource],
    req: &BrowseRequest,
    revision: SearchRevision,
    cancelled: &impl Fn() -> bool,
) -> Result<BrowsePage, BrowseError> {
    browse_sources_filtered(sources, req, revision, &HashSet::new(), cancelled)
}

pub(crate) fn browse_sources_filtered(
    stores: &[&dyn SearchSource],
    req: &BrowseRequest,
    revision: SearchRevision,
    catalog_paths: &HashSet<String>,
    cancelled: &impl Fn() -> bool,
) -> Result<BrowsePage, BrowseError> {
    if req
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.revision != revision || cursor.category != req.category)
    {
        return Err(BrowseError::CursorInvalid);
    }
    if !(1..=100).contains(&req.page_size) {
        return Err(BrowseError::Unavailable("无效的每页条目数".into()));
    }
    let limit = usize::from(req.page_size);
    let mut counts = CategoryCounts::default();
    let mut heap = BinaryHeap::<Ranked>::new();
    let app_keys: HashSet<_> = stores
        .iter()
        .flat_map(|store| store.apps_slice())
        .filter_map(|app| app.file().map(|entry| normalize_dir_key(&entry.path)))
        .collect();
    let after = req.cursor.as_ref().map(|cursor| {
        (
            Reverse(cursor.last_modified_ts),
            cursor.last_path_key.as_str(),
        )
    });

    let mut consider =
        |src: &dyn SearchSource, score: i64, key: &dyn Fn() -> String, row: Candidate| {
            if heap.len() > limit && heap.peek().is_some_and(|last| last.score > score) {
                return;
            }
            if after.is_some_and(|(Reverse(time), _)| score > time) {
                return;
            }
            let key = key();
            if src.has_overlay_masks() && src.is_overlay_masked(&key) {
                return;
            }
            if after.is_none_or(|cursor| (Reverse(score), key.as_str()) > cursor) {
                keep(&mut heap, limit + 1, Ranked { score, key, row });
            }
        };
    for (source, store) in stores.iter().enumerate() {
        for idx in 0..store.source_files_len() {
            if idx % 1024 == 0 && cancelled() {
                return Err(BrowseError::Cancelled);
            }
            let Some(file) = store.file_node(idx) else {
                continue;
            };
            if !file.is_alive() {
                continue;
            }
            let score = store.modified_ts(idx).max(0);
            let kind = file.category();
            let key =
                || {
                    normalize_dir_key(&store.materialize_path(
                        file.parent,
                        store.pool_str(file.name_off, file.name_len),
                    ))
                };
            if kind == FileCategory::App
                && req.category == FileCategory::App
                && (!app_keys.is_empty() || !catalog_paths.is_empty())
            {
                let key = key();
                if !app_keys.contains(&key) && !catalog_paths.contains(&key) {
                    if store.has_overlay_masks() && store.is_overlay_masked(&key) {
                        continue;
                    }
                    counts.inc(kind);
                    consider(*store, score, &|| key.clone(), Candidate::File(source, idx));
                }
                continue;
            }
            counts.inc(kind);
            if req.category == kind || (req.category == FileCategory::All && !file.is_dir()) {
                consider(*store, score, &key, Candidate::File(source, idx));
            }
        }
        for (idx, app) in store.apps_slice().iter().enumerate() {
            counts.inc(app.category());
            if req.category == FileCategory::App {
                consider(
                    *store,
                    app.modified_ts().max(0),
                    &|| app.key(),
                    Candidate::App(source, idx),
                );
            }
        }
    }
    if cancelled() {
        return Err(BrowseError::Cancelled);
    }
    let has_more = heap.len() > limit;
    let rows = heap.into_sorted_vec();
    let next_cursor = has_more.then(|| {
        let tail = &rows[limit - 1];
        BrowseCursor {
            revision,
            category: req.category,
            last_modified_ts: tail.score,
            last_path_key: tail.key.clone(),
        }
    });
    let items = rows
        .into_iter()
        .take(limit)
        .map(|row| materialize(stores, row))
        .collect();
    Ok(BrowsePage {
        items,
        counts,
        next_cursor,
        revision,
    })
}

/// Match the ranked-page cursor and merge order for empty queries.
pub(crate) fn empty_ranked_page(
    store: &dyn SearchSource,
    request: &RankedPageRequest,
    catalog_paths: &HashSet<String>,
    cancelled: &impl Fn() -> bool,
) -> Option<RankedPageCandidates> {
    const USED_WINDOW_MS: i64 = 30 * DAY_MS;
    const RECENT_WINDOW_SEC: i64 = 14 * 86_400;
    // Every intra-band offset stays far below the 1<<56 band stride.
    const MAX_TS_OFFSET: i64 = 1i64 << 50;
    const OPENED_SCORE_SCALE: i64 = 1i64 << 40;
    const RECENT_APP_USAGE_OFFSET: i64 = 1i64 << 54;

    const BAND_USED_APP: i64 = 4i64 << 56;
    const BAND_OTHER_APP: i64 = 3i64 << 56;
    const BAND_USED_FILE: i64 = 2i64 << 56;
    const BAND_RECENT_FILE: i64 = 1i64 << 56;
    const BAND_OLD_FILE: i64 = 0;

    let now = request.context.now_ms.max(0);
    let now_sec = now / 1000;
    let ts_cap = if now > 0 {
        now_sec.min(MAX_TS_OFFSET)
    } else {
        MAX_TS_OFFSET
    };
    let opened_since = now.saturating_sub(USED_WINDOW_MS);
    let recent_since_sec = now_sec.saturating_sub(RECENT_WINDOW_SEC);
    let usage: HashMap<_, _> = request
        .context
        .usage
        .iter()
        .filter_map(|(path, stats)| {
            if now == 0 || stats.open_count == 0 {
                return None;
            }
            let opened = stats.last_opened_at_ms.unwrap_or(0).clamp(0, now);
            let weight = frequency_bonus(stats.open_count) + opened_bonus(Some(opened), now);
            // Keep the tiebreak below one weight point and leave room for the app tier.
            let offset = weight * OPENED_SCORE_SCALE + (opened / 1000).min(OPENED_SCORE_SCALE - 1);
            let offset = if opened > 0 && opened >= opened_since {
                offset + RECENT_APP_USAGE_OFFSET
            } else {
                offset
            };
            Some((normalize_dir_key(path), offset))
        })
        .collect();
    let file_usage = indexed_boosts(store, &usage);
    let duplicate_files = indexed_app_files(store, catalog_paths);
    let limit = usize::from(request.page_size);
    let mut heap: BinaryHeap<Ranked> = BinaryHeap::new();
    let mut counts = CategoryCounts::default();
    let mut noisy_parents = HashMap::new();
    let after = request
        .cursor
        .as_ref()
        .map(|cursor| (Reverse(cursor.last_score), cursor.last_key.as_str()));
    let mut consider =
        |src: &dyn SearchSource, score: i64, row: Candidate, key: &dyn Fn() -> String| {
            if heap.len() > limit && heap.peek().is_some_and(|last| score < last.score) {
                return;
            }
            if after.is_some_and(|(Reverse(previous), _)| score > previous) {
                return;
            }
            let key = key();
            if src.has_overlay_masks() && src.is_overlay_masked(&key) {
                return;
            }
            if after.is_none_or(|cursor| (Reverse(score), key.as_str()) > cursor) {
                keep(&mut heap, limit + 1, Ranked { score, key, row });
            }
        };
    for idx in 0..store.source_files_len() {
        if idx % 1024 == 0 && cancelled() {
            return None;
        }
        let Some(file) = store.file_node(idx) else {
            continue;
        };
        if !file.is_alive() || (!duplicate_files.is_empty() && duplicate_files.contains(&idx)) {
            continue;
        }
        let name = store.pool_str(file.name_off, file.name_len);
        if store.is_file_overlay_masked(file.parent, name) {
            continue;
        }
        let cat = file.category();
        counts.inc(cat);
        if cat != request.category && (request.category != FileCategory::All || file.is_dir()) {
            continue;
        }
        let is_app = cat == FileCategory::App;
        let modified_ts = store.modified_ts(idx);
        let created_sec = store.created_ts(idx).and_then(|ts| i64::try_from(ts).ok());
        let latest_sec = created_sec
            .unwrap_or(0)
            .max(modified_ts.max(0))
            .min(ts_cap)
            .clamp(0, MAX_TS_OFFSET);
        let score = if is_app {
            file_usage
                .get(&idx)
                .copied()
                .map_or(BAND_OTHER_APP + latest_sec, |offset| BAND_USED_APP + offset)
        } else if let Some(offset) = file_usage.get(&idx).copied() {
            BAND_USED_FILE + offset % RECENT_APP_USAGE_OFFSET
        } else if now > 0
            && latest_sec > 0
            && latest_sec >= recent_since_sec
            && !is_recent_file_noise(name, file.is_dir())
            && !*noisy_parents.entry(file.parent).or_insert_with(|| {
                store
                    .materialize_path(file.parent, "")
                    .split(['/', '\\'])
                    .any(is_noise_dir)
            })
        {
            let created_offset = if created_sec.is_some_and(|ts| ts >= recent_since_sec) {
                3_600
            } else {
                0
            };
            BAND_RECENT_FILE + latest_sec + created_offset
        } else {
            BAND_OLD_FILE + modified_ts.clamp(0, MAX_TS_OFFSET)
        };
        consider(store, score, Candidate::File(0, idx), &|| {
            normalize_dir_key(&store.materialize_path(file.parent, name))
        });
    }
    for (idx, app) in store.apps_slice().iter().enumerate() {
        if idx % 1024 == 0 && cancelled() {
            return None;
        }
        counts.inc(app.category());
        if request.category != FileCategory::All && request.category != app.category() {
            continue;
        }
        let key = app.key();
        let activity_sec = app
            .activity_ts()
            .max(app.modified_ts())
            .clamp(0, ts_cap)
            .clamp(0, MAX_TS_OFFSET);
        let score = if let Some(offset) = usage.get(&key).copied() {
            BAND_USED_APP + offset
        } else {
            BAND_OTHER_APP + activity_sec
        };
        consider(store, score, Candidate::App(0, idx), &|| key.clone());
    }
    if cancelled() {
        return None;
    }
    let has_more = heap.len() > limit;
    let sources: [&dyn SearchSource; 1] = [store];
    let items = heap
        .into_sorted_vec()
        .into_iter()
        .take(limit)
        .map(|row| materialize(&sources, row))
        .collect();
    Some(RankedPageCandidates {
        items,
        counts,
        has_more,
    })
}

fn is_recent_file_noise(name: &str, is_dir: bool) -> bool {
    const NOISE_EXTENSIONS: &[&str] = &[
        "log",
        "tmp",
        "temp",
        "wal",
        "shm",
        "ldb",
        "lock",
        "etl",
        "pf",
        "cache",
        "bak",
        "dmp",
        "part",
        "crdownload",
    ];
    if is_dir {
        return is_noise_dir(name);
    }
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        NOISE_EXTENSIONS
            .iter()
            .any(|noise| ext.eq_ignore_ascii_case(noise))
    })
}

fn is_noise_dir(name: &str) -> bool {
    const NOISE_DIRS: &[&str] = &[
        "temp",
        "tmp",
        "cache",
        "caches",
        ".cache",
        "cacheddata",
        "code cache",
        "gpucache",
        "d3dscache",
        "crashdumps",
        "npm-cache",
        "__pycache__",
        "inetcache",
    ];
    NOISE_DIRS
        .iter()
        .any(|noise| name.eq_ignore_ascii_case(noise))
}

fn materialize(sources: &[&dyn SearchSource], row: Ranked) -> SearchResultItem {
    match row.row {
        Candidate::App(source, idx) => sources[source].apps_slice()[idx].item(row.score),
        Candidate::File(source, idx) => {
            result_item(sources[source].materialize_entry(idx), row.score)
        }
    }
}

fn result_item(entry: FileEntry, score: i64) -> SearchResultItem {
    SearchResultItem {
        id: format!("file:{}", entry.path),
        title: entry.name.clone(),
        subtitle: entry.parent_dir.clone(),
        kind_label: entry.category.label().into(),
        icon_key: None,
        file_entry: Some(entry),
        command_id: None,
        payload: None,
        score,
        is_top_row: false,
        source_name: "文件索引".into(),
        placement: None,
        secondary_actions: Vec::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecommendationGroup {
    UsedApp,
    NewFile,
    UsedFile,
    App,
    ModifiedFile,
}

pub type Recommendation = (RecommendationGroup, SearchResultItem);

pub fn recommendation_candidates(
    stores: &[&IndexStore],
    category: FileCategory,
    context: &RankingContext,
    app_paths: &HashSet<String>,
    cancelled: &impl Fn() -> bool,
) -> Option<Vec<Recommendation>> {
    let sources: Vec<&dyn SearchSource> = stores.iter().map(|s| *s as &dyn SearchSource).collect();
    recommendation_sources(&sources, category, context, app_paths, cancelled)
}

pub(crate) fn recommendation_sources(
    stores: &[&dyn SearchSource],
    category: FileCategory,
    context: &RankingContext,
    app_paths: &HashSet<String>,
    cancelled: &impl Fn() -> bool,
) -> Option<Vec<Recommendation>> {
    use RecommendationGroup::*;
    let mut heaps: [BinaryHeap<Ranked>; 5] = std::array::from_fn(|_| BinaryHeap::new());
    let own: HashSet<_> = stores
        .iter()
        .flat_map(|s| s.apps_slice())
        .filter_map(|app| app.file().map(|entry| normalize_dir_key(&entry.path)))
        .collect();
    let epoch = u64::try_from(context.now_ms.max(0) / 1000).unwrap_or(0);
    let cutoff = epoch.saturating_sub((30 * DAY_MS / 1000) as u64);
    let mut select = |candidate,
                      src: &dyn SearchSource,
                      path: &dyn Fn() -> String,
                      kind: FileCategory,
                      created: Option<u64>,
                      modified,
                      usage: i64| {
        if category != FileCategory::All && category != kind {
            return;
        }
        let (group, score) = if kind == FileCategory::App {
            if usage > 0 {
                (UsedApp, usage)
            } else {
                (App, 0)
            }
        } else if let Some(created) = created.filter(|ts| *ts >= cutoff) {
            (NewFile, created.min(epoch) as i64)
        } else if usage > 0 {
            (UsedFile, usage)
        } else {
            (ModifiedFile, modified)
        };
        let heap = &mut heaps[group as usize];
        if heap.len() == 50 && heap.peek().is_some_and(|worst| worst.score > score) {
            return;
        }
        let key = path();
        if src.has_overlay_masks() && src.is_overlay_masked(&key) {
            return;
        }
        if matches!(candidate, Candidate::File(_, _))
            && (own.contains(&key) || app_paths.contains(&key))
        {
            return;
        }
        keep(
            heap,
            50,
            Ranked {
                score,
                key,
                row: candidate,
            },
        );
    };
    let boosts: HashMap<_, _> = context
        .usage
        .iter()
        .map(|(path, stats)| {
            (
                path.clone(),
                frequency_bonus(stats.open_count)
                    + opened_bonus(stats.last_opened_at_ms, context.now_ms),
            )
        })
        .collect();
    for (source, store) in stores.iter().enumerate() {
        let file_boosts = crate::search::indexed_boosts(*store, &boosts);
        for idx in 0..store.source_files_len() {
            if idx % 1024 == 0 && cancelled() {
                return None;
            }
            let Some(file) = store.file_node(idx) else {
                continue;
            };
            let cat = file.category();
            if !file.is_alive()
                || file.is_dir()
                || (category != FileCategory::All && category != cat)
            {
                continue;
            }
            let path =
                || {
                    normalize_dir_key(&store.materialize_path(
                        file.parent,
                        store.pool_str(file.name_off, file.name_len),
                    ))
                };
            select(
                Candidate::File(source, idx),
                *store,
                &path,
                cat,
                store.created_ts(idx),
                store.modified_ts(idx),
                file_boosts.get(&idx).copied().unwrap_or(0),
            );
        }
        for (idx, app) in store.apps_slice().iter().enumerate() {
            let key = app.key();
            select(
                Candidate::App(source, idx),
                *store,
                &|| key.clone(),
                app.category(),
                None,
                app.modified_ts(),
                boosts.get(&key).copied().unwrap_or(0),
            );
        }
    }
    if cancelled() {
        return None;
    }
    Some(
        [UsedApp, NewFile, UsedFile, App, ModifiedFile]
            .into_iter()
            .zip(heaps)
            .flat_map(|(group, heap)| {
                heap.into_sorted_vec()
                    .into_iter()
                    .map(move |row| (group, materialize(stores, row)))
            })
            .collect(),
    )
}

pub fn select_recommendations(candidates: Vec<Recommendation>) -> Vec<SearchResultItem> {
    use RecommendationGroup::*;
    let mut buckets: [Vec<(String, SearchResultItem)>; 5] = std::array::from_fn(|_| Vec::new());
    for (group, item) in candidates {
        let key = item
            .file_entry
            .as_ref()
            .map_or_else(|| item.id.clone(), |entry| normalize_dir_key(&entry.path));
        buckets[group as usize].push((key, item));
    }
    for (idx, bucket) in buckets.iter_mut().enumerate() {
        bucket.sort_by(|a, b| {
            b.1.score
                .cmp(&a.1.score)
                .then_with(|| {
                    if idx == App as usize {
                        a.1.title.to_lowercase().cmp(&b.1.title.to_lowercase())
                    } else {
                        Ordering::Equal
                    }
                })
                .then_with(|| a.0.cmp(&b.0))
        });
    }
    let mut queues = buckets.map(|items| items.into_iter());
    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(50);
    for (group, count) in [
        (UsedApp, 30),
        (NewFile, 20),
        (UsedApp, 50),
        (NewFile, 50),
        (UsedFile, 50),
        (App, 50),
        (ModifiedFile, 50),
    ] {
        let until = (result.len() + count).min(50);
        for (key, item) in queues[group as usize].by_ref() {
            if seen.insert(key) {
                result.push(item);
            }
            if result.len() == until {
                break;
            }
        }
        if result.len() == 50 {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_quick_empty_quota_and_cold_start() {
        let mut store = IndexStore::new();
        let parent = store.insert_dir(crate::NO_PARENT, "suggestions", false, false);
        let mut context = RankingContext {
            now_ms: 1_750_000_000_000,
            ..Default::default()
        };
        for i in 0..40 {
            let app = format!("app{i:02}.exe");
            store.insert_file(parent, &app, "exe", FileCategory::App, 1, 100, false, false);
            let key = normalize_dir_key(&store.materialize_path(parent, &app));
            context.usage.insert(
                key,
                crate::ranking::UsageStats {
                    open_count: 5,
                    last_opened_at_ms: Some(context.now_ms),
                },
            );
            store.insert_file(
                parent,
                &format!("file{i:02}.txt"),
                "txt",
                FileCategory::Document,
                1,
                100,
                false,
                false,
            );
            store.set_last_created_ts(Some(context.now_ms as u64 / 1000));
        }
        let rows = select_recommendations(
            recommendation_candidates(
                &[&store],
                FileCategory::All,
                &context,
                &HashSet::new(),
                &|| false,
            )
            .unwrap(),
        );
        assert_eq!(rows.len(), 50);
        assert!(
            rows[..30]
                .iter()
                .all(|item| item.file_entry.as_ref().unwrap().category == FileCategory::App)
        );
        assert!(
            rows[30..]
                .iter()
                .all(|item| item.file_entry.as_ref().unwrap().category == FileCategory::Document)
        );
        let cold = select_recommendations(
            recommendation_candidates(
                &[&store],
                FileCategory::All,
                &RankingContext::default(),
                &HashSet::new(),
                &|| false,
            )
            .unwrap(),
        );
        assert_eq!(cold.len(), 50);
    }

    #[test]
    #[ignore = "synthetic 2M entry benchmark; run explicitly in release mode"]
    fn bench_browse_page() {
        let mut store = IndexStore::new();
        for group in 0..2000 {
            let parent =
                store.insert_dir(crate::NO_PARENT, &format!("group-{group:04}"), false, false);
            for idx in 0..1000 {
                let time = ((idx * 27 + group * 13) % 10_000) as i64;
                store.insert_file(
                    parent,
                    &format!("fixture-{idx:04}.txt"),
                    "txt",
                    FileCategory::Document,
                    1,
                    time,
                    false,
                    false,
                );
            }
        }
        let request = BrowseRequest {
            category: FileCategory::All,
            page_size: 100,
            cursor: None,
        };
        let time_page = || {
            let start = std::time::Instant::now();
            let page =
                browse_stores(&[&store], &request, SearchRevision::default(), &|| false).unwrap();
            assert_eq!(page.items.len(), 100);
            start.elapsed().as_secs_f64() * 1000.0
        };
        let _ = time_page();
        let mut times: Vec<_> = (0..20).map(|_| time_page()).collect();
        times.sort_by(f64::total_cmp);
        eprintln!(
            "browse first page, 2M entries: p50={:.2}ms p95={:.2}ms",
            times[9], times[18]
        );
    }

    #[test]
    fn browse_all_1205_entries() {
        let mut store = IndexStore::new();
        let parent = store.insert_dir(crate::NO_PARENT, "browse-fixture", false, false);
        for idx in 0..1205 {
            store.insert_file(
                parent,
                &format!("doc{idx:04}.txt"),
                "txt",
                FileCategory::Document,
                1,
                100,
                false,
                false,
            );
        }
        store.insert_file(
            parent,
            "folder",
            "",
            FileCategory::Folder,
            0,
            200,
            false,
            false,
        );
        let rev = SearchRevision::default();
        let cancel = || false;
        let mut req = BrowseRequest {
            category: FileCategory::All,
            page_size: 100,
            cursor: None,
        };
        let mut names = Vec::new();
        loop {
            let page = browse_stores(&[&store], &req, rev, &cancel).unwrap();
            assert!(page.items.len() <= 100);
            names.extend(page.items.into_iter().map(|r| r.title));
            let Some(next) = page.next_cursor else {
                break;
            };
            req.cursor = Some(next);
        }
        assert_eq!(names.len(), 1205);
        assert_eq!(names[0], "doc0000.txt");
        assert_eq!(names[1204], "doc1204.txt");
        assert!(names.windows(2).all(|w| w[0] < w[1]));
        assert!(matches!(
            browse_stores(&[&store], &req, SearchRevision { files: 1, ..rev }, &cancel),
            Err(BrowseError::CursorInvalid)
        ));
    }
}
