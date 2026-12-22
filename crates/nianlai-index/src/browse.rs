//! Bounded empty-query ranking and keyset pagination over the current arena.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};

use nianlai_ext_sdk::{FileCategory, FileEntry, SearchResultItem};
use serde::{Deserialize, Serialize};

use crate::arena::{CategoryCounts, FLAG_IS_DIR, IndexStore};
use crate::exclusion::normalize_dir_key;
use crate::ranking::{DAY_MS, RankingContext, frequency_bonus, opened_bonus};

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
        .map(|app| normalize_dir_key(&app.path))
        .collect();
    let after = req.cursor.as_ref().map(|cursor| {
        (
            Reverse(cursor.last_modified_ts),
            cursor.last_path_key.as_str(),
        )
    });

    let mut consider = |score: i64, key: String, row: Candidate| {
        if after.is_none_or(|cursor| (Reverse(score), key.as_str()) > cursor) {
            keep(&mut heap, limit + 1, Ranked { score, key, row });
        }
    };
    for (source, store) in stores.iter().enumerate() {
        for (idx, file) in store.files().iter().enumerate() {
            if idx % 1024 == 0 && cancelled() {
                return Err(BrowseError::Cancelled);
            }
            if !file.alive {
                continue;
            }
            let score = file.modified_ts.max(0);
            let kind = file.category;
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
                if app_keys.contains(&key) || catalog_paths.contains(&key) {
                    continue;
                }
                counts.inc(kind);
                consider(score, key, Candidate::File(source, idx));
                continue;
            }
            counts.inc(kind);
            if req.category == kind
                || (req.category == FileCategory::All && file.flags & FLAG_IS_DIR == 0)
            {
                consider(score, key(), Candidate::File(source, idx));
            }
        }
        for (idx, app) in store.apps_slice().iter().enumerate() {
            counts.inc(app.category);
            if req.category == FileCategory::App {
                consider(
                    app.modified_ts.max(0),
                    normalize_dir_key(&app.path),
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

fn materialize(stores: &[&IndexStore], row: Ranked) -> SearchResultItem {
    let (entry, app) = match row.row {
        Candidate::App(source, idx) => (stores[source].apps_slice()[idx].clone(), true),
        Candidate::File(source, idx) => (stores[source].materialize_entry(idx), false),
    };
    result_item(entry, app, row.score)
}

fn result_item(entry: FileEntry, app: bool, score: i64) -> SearchResultItem {
    SearchResultItem {
        id: format!("{}:{}", if app { "app" } else { "file" }, entry.path),
        title: entry.name.clone(),
        subtitle: entry.parent_dir.clone(),
        kind_label: entry.category.label().into(),
        icon_key: None,
        file_entry: Some(entry),
        command_id: None,
        payload: None,
        score,
        is_top_row: false,
        source_name: if app { "应用程序" } else { "文件索引" }.into(),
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
    use RecommendationGroup::*;
    let mut heaps: [BinaryHeap<Ranked>; 5] = std::array::from_fn(|_| BinaryHeap::new());
    let own: HashSet<_> = stores
        .iter()
        .flat_map(|s| s.apps_slice())
        .map(|app| normalize_dir_key(&app.path))
        .collect();
    let epoch = u64::try_from(context.now_ms.max(0) / 1000).unwrap_or(0);
    let cutoff = epoch.saturating_sub((30 * DAY_MS / 1000) as u64);
    let mut select =
        |candidate, key: String, kind: FileCategory, created: Option<u64>, modified| {
            if category != FileCategory::All && category != kind {
                return;
            }
            let usage = context.usage.get(&key).map_or(0, |stats| {
                frequency_bonus(stats.open_count)
                    + opened_bonus(stats.last_opened_at_ms, context.now_ms)
            });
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
            keep(
                &mut heaps[group as usize],
                50,
                Ranked {
                    score,
                    key,
                    row: candidate,
                },
            );
        };
    for (source, store) in stores.iter().enumerate() {
        for (idx, file) in store.files().iter().enumerate() {
            if idx % 1024 == 0 && cancelled() {
                return None;
            }
            if !file.alive
                || file.flags & FLAG_IS_DIR != 0
                || (category != FileCategory::All && category != file.category)
            {
                continue;
            }
            let key = normalize_dir_key(
                &store.materialize_path(file.parent, store.pool_str(file.name_off, file.name_len)),
            );
            if !own.contains(&key) && !app_paths.contains(&key) {
                select(
                    Candidate::File(source, idx),
                    key,
                    file.category,
                    store.created_ts(idx),
                    file.modified_ts,
                );
            }
        }
        for (idx, app) in store.apps_slice().iter().enumerate() {
            select(
                Candidate::App(source, idx),
                normalize_dir_key(&app.path),
                app.category,
                None,
                app.modified_ts,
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
