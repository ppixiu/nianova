//! Parallel directory fallback scanner, live `notify` watcher, and engine facade.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nianlai_ext_sdk::{FileCategory, FileEntry, Result, SearchResultItem};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use tracing::{debug, warn};

use crate::arena::{CategoryCounts, IndexMode, IndexStats, IndexStore, key_name};
use crate::exclusion::{
    ExclusionConfig, ExclusionMatcher, RuleDiff, normalize_dir_key, normalize_path_for_match,
};
use crate::search::SearchEngine;
use crate::snapshot::{
    DecodeOutcome, SnapshotLoadStatus, decode_snapshot, encode_snapshot, exclusion_config_hash,
};

#[cfg(windows)]
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
#[cfg(windows)]
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

struct ScannedFile {
    name: String,
    ext: String,
    category: FileCategory,
    size_bytes: u64,
    modified_ts: i64,
    is_hidden: bool,
    is_system: bool,
}

struct ScannedDir {
    path: PathBuf,
    name: String,
    modified_ts: i64,
    is_hidden: bool,
    is_system: bool,
    files: Vec<ScannedFile>,
}

/// Callback invoked on background threads when index status, scanning state, or counts change.
pub type StatusCallback = Arc<dyn Fn() + Send + Sync>;

/// Callback invoked off-lock after a full background scan commits fresh data to the index store.
pub type SnapshotCallback = Arc<dyn Fn() + Send + Sync>;

struct ScanGuard {
    active_scans: Arc<AtomicUsize>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    merged: bool,
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        let prev = self.active_scans.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 || self.merged {
            notify_status(&self.status_callback);
        }
    }
}

fn notify_status(callback_slot: &Mutex<Option<StatusCallback>>) {
    let cb = callback_slot.lock().clone();
    if let Some(cb) = cb {
        cb();
    }
}

fn notify_snapshot(callback_slot: &Mutex<Option<SnapshotCallback>>) {
    let cb = callback_slot.lock().clone();
    if let Some(cb) = cb {
        cb();
    }
}

enum PathSyncPlan {
    Remove,
    UpsertFile(FileEntry),
    MergeDir {
        name: String,
        is_hidden: bool,
        is_system: bool,
        scanned: Vec<ScannedDir>,
    },
    Noop,
}

/// Scans `roots` in parallel using `rayon::scope` + `std::fs::read_dir` into `store`.
///
/// Excluded directories are pruned immediately without descending into their subtrees.
pub fn sync_scan_into_store(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    store: &mut IndexStore,
) {
    let dummy_stop = AtomicBool::new(false);
    let dummy_paused = AtomicBool::new(false);
    let dummy_gen = AtomicU64::new(0);
    let scanned = parallel_walk(
        roots,
        matcher,
        &dummy_stop,
        &dummy_paused,
        &dummy_gen,
        0,
        None,
    );
    insert_scanned_dirs(store, scanned);
}

/// Fallback directory indexing engine with live filesystem watching and incremental rule diffs.
pub struct FallbackIndexEngine {
    store: Arc<RwLock<IndexStore>>,
    config: Arc<RwLock<ExclusionConfig>>,
    matcher: Arc<RwLock<Arc<ExclusionMatcher>>>,
    paused: Arc<AtomicBool>,
    pending_rescan: Arc<AtomicBool>,
    active_scans: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
    scan_gen: Arc<AtomicU64>,
    query_gen: Arc<AtomicU64>,
    data_gen: Arc<AtomicU64>,
    saved_gen: Arc<AtomicU64>,
    last_updated_ts: Arc<AtomicI64>,
    roots: Arc<RwLock<Vec<PathBuf>>>,
    search_engine: SearchEngine,
    watcher: Mutex<Option<RecommendedWatcher>>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    snapshot_callback: Arc<Mutex<Option<SnapshotCallback>>>,
}

impl FallbackIndexEngine {
    /// Creates a new engine compiled with `config`.
    pub fn new(config: ExclusionConfig) -> Result<Self> {
        let matcher = Arc::new(ExclusionMatcher::compile(&config)?);
        Ok(Self {
            store: Arc::new(RwLock::new(IndexStore::new())),
            config: Arc::new(RwLock::new(config)),
            matcher: Arc::new(RwLock::new(matcher)),
            paused: Arc::new(AtomicBool::new(false)),
            pending_rescan: Arc::new(AtomicBool::new(false)),
            active_scans: Arc::new(AtomicUsize::new(0)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            scan_gen: Arc::new(AtomicU64::new(0)),
            query_gen: Arc::new(AtomicU64::new(0)),
            data_gen: Arc::new(AtomicU64::new(0)),
            saved_gen: Arc::new(AtomicU64::new(0)),
            last_updated_ts: Arc::new(AtomicI64::new(0)),
            roots: Arc::new(RwLock::new(Vec::new())),
            search_engine: SearchEngine::new(),
            watcher: Mutex::new(None),
            status_callback: Arc::new(Mutex::new(None)),
            snapshot_callback: Arc::new(Mutex::new(None)),
        })
    }

    /// Registers a callback invoked whenever index status, scanning state, or counts change.
    pub fn set_status_callback(&self, cb: StatusCallback) {
        *self.status_callback.lock() = Some(cb);
    }

    /// Registers a callback invoked off-lock after a full background scan commits new data.
    pub fn set_snapshot_callback(&self, cb: SnapshotCallback) {
        *self.snapshot_callback.lock() = Some(cb);
    }

    /// Returns `true` when indexed files or exclusion state changed since the last snapshot export or load.
    pub fn is_snapshot_dirty(&self) -> bool {
        self.data_gen.load(Ordering::Acquire) != self.saved_gen.load(Ordering::Acquire)
    }

    /// Serializes the current index store and canonical config metadata into compact binary bytes.
    ///
    /// Returns `Ok(None)` if no roots are configured or the index contains zero files and zero dirs.
    pub fn export_snapshot_bytes(&self) -> Result<Option<Vec<u8>>> {
        let (snap, captured_gen, saved_at_ts, roots, exclusion_hash) = {
            let store = self.store.read();
            let roots = self.roots.read().clone();
            if roots.is_empty() || (store.is_empty() && store.dir_count() == 0) {
                return Ok(None);
            }
            let exclusion_hash = exclusion_config_hash(&self.config.read());
            let snap = store.export_snapshot()?;
            let captured_gen = self.data_gen.load(Ordering::Acquire);
            let saved_at_ts = self.last_updated_ts.load(Ordering::Acquire);
            (snap, captured_gen, saved_at_ts, roots, exclusion_hash)
        };

        let bytes = encode_snapshot(saved_at_ts, &roots, exclusion_hash, snap)?;
        self.saved_gen.fetch_max(captured_gen, Ordering::AcqRel);
        Ok(Some(bytes))
    }

    /// Validates and hydrates the index store from compact snapshot bytes while preserving `apps`.
    pub fn load_snapshot_bytes(
        &self,
        bytes: &[u8],
        expected_roots: &[PathBuf],
    ) -> Result<SnapshotLoadStatus> {
        let (file_count, dir_count, saved_at_ts) = {
            let mut store = self.store.write();
            let payload = match decode_snapshot(bytes, expected_roots, &self.config.read()) {
                DecodeOutcome::Payload(p) => p,
                DecodeOutcome::MismatchedConfig => {
                    return Ok(SnapshotLoadStatus::MismatchedConfig);
                }
                DecodeOutcome::InvalidOrCorrupt => {
                    return Ok(SnapshotLoadStatus::InvalidOrCorrupt);
                }
            };
            let saved_at_ts = payload.saved_at_ts;
            let (file_count, dir_count) = match store.load_snapshot(payload.store) {
                Ok(counts) => counts,
                Err(err) => {
                    warn!("rejected corrupt index snapshot: {err}");
                    return Ok(SnapshotLoadStatus::InvalidOrCorrupt);
                }
            };
            *self.roots.write() = dedup_roots(expected_roots.to_vec());
            let cur_gen = self.data_gen.load(Ordering::Acquire);
            self.saved_gen.store(cur_gen, Ordering::Release);
            self.last_updated_ts.store(saved_at_ts, Ordering::Release);
            (file_count, dir_count, saved_at_ts)
        };

        notify_status(&self.status_callback);
        Ok(SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            saved_at_ts,
        })
    }

    /// Starts a background full scan across `roots` and attaches a recursive `notify` watcher.
    pub fn start_full_scan(&self, roots: Vec<PathBuf>) {
        let roots = dedup_roots(roots);
        *self.roots.write() = roots.clone();
        if self.paused.load(Ordering::Acquire) {
            self.pending_rescan.store(true, Ordering::Release);
            if !self.paused.load(Ordering::Acquire) {
                // Re-check in case set_paused(false) raced right after the first load.
                self.pending_rescan.store(false, Ordering::Release);
            } else {
                return;
            }
        } else {
            self.pending_rescan.store(false, Ordering::Release);
        }
        self.stop_flag.store(false, Ordering::Release);
        let my_scan_gen = self.scan_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let prev_active = self.active_scans.fetch_add(1, Ordering::AcqRel);
        if prev_active == 0 {
            notify_status(&self.status_callback);
        }

        let store = Arc::clone(&self.store);
        let matcher_slot = Arc::clone(&self.matcher);
        let paused = Arc::clone(&self.paused);
        let active_scans = Arc::clone(&self.active_scans);
        let stop_flag = Arc::clone(&self.stop_flag);
        let scan_gen = Arc::clone(&self.scan_gen);
        let data_gen = Arc::clone(&self.data_gen);
        let last_updated_ts = Arc::clone(&self.last_updated_ts);
        let status_callback = Arc::clone(&self.status_callback);
        let snapshot_callback = Arc::clone(&self.snapshot_callback);
        let watch_roots = roots.clone();

        let spawn_res = std::thread::Builder::new()
            .name("nianlai-index-scan".into())
            .spawn(move || {
                let mut guard = ScanGuard {
                    active_scans,
                    status_callback,
                    merged: false,
                };
                let scan_matcher = Arc::clone(&matcher_slot.read());
                let scanned = parallel_walk(
                    &roots,
                    &scan_matcher,
                    &stop_flag,
                    &paused,
                    &scan_gen,
                    my_scan_gen,
                    None,
                );

                if stop_flag.load(Ordering::Acquire)
                    || paused.load(Ordering::Acquire)
                    || scan_gen.load(Ordering::Acquire) != my_scan_gen
                {
                    return;
                }

                let mut fresh = IndexStore::new();
                insert_scanned_dirs(&mut fresh, scanned);

                let current_matcher = Arc::clone(&matcher_slot.read());
                if !Arc::ptr_eq(&scan_matcher, &current_matcher) {
                    fresh.prune(&current_matcher);
                }

                let mut target = store.write();
                if stop_flag.load(Ordering::Acquire)
                    || scan_gen.load(Ordering::Acquire) != my_scan_gen
                {
                    return;
                }
                let preserved_apps = target.apps();
                fresh.replace_apps(preserved_apps);
                *target = fresh;
                data_gen.fetch_add(1, Ordering::AcqRel);
                drop(target);

                last_updated_ts.store(now_unix_ts(), Ordering::Release);
                guard.merged = true;
                notify_snapshot(&snapshot_callback);
            });

        if let Err(err) = spawn_res {
            let prev = self.active_scans.fetch_sub(1, Ordering::AcqRel);
            warn!("failed to spawn index scan thread: {err}");
            if prev == 1 {
                notify_status(&self.status_callback);
            }
        }

        self.attach_watcher(&watch_roots);
    }

    /// Applies updated exclusion rules incrementally, pruning in memory and rescanning only as needed.
    pub fn apply_exclusion_config(&self, next: ExclusionConfig) -> Result<RuleDiff> {
        let new_matcher = Arc::new(ExclusionMatcher::compile(&next)?);
        let next_hash = exclusion_config_hash(&next);
        let (diff, pruned) = {
            let mut store = self.store.write();
            let prev_cfg = self.config.read().clone();
            let prev_hash = exclusion_config_hash(&prev_cfg);
            let mut diff = prev_cfg.diff(&next);

            *self.config.write() = next;
            *self.matcher.write() = Arc::clone(&new_matcher);

            let pruned = if diff.has_additions {
                let pruned = store.prune(&new_matcher);
                diff.newly_excluded_count = pruned;
                self.last_updated_ts.store(now_unix_ts(), Ordering::Release);
                pruned
            } else {
                0
            };

            if pruned > 0 || prev_hash != next_hash {
                self.data_gen.fetch_add(1, Ordering::AcqRel);
            }
            (diff, pruned)
        };
        if pruned > 0 {
            notify_status(&self.status_callback);
        }

        if self.paused.load(Ordering::Acquire) {
            if diff.needs_full_rescan || !diff.removed_dirs.is_empty() {
                self.pending_rescan.store(true, Ordering::Release);
            }
            return Ok(diff);
        }

        let roots = self.roots.read().clone();
        if roots.is_empty() {
            return Ok(diff);
        }

        if diff.needs_full_rescan
            || (!diff.removed_dirs.is_empty() && self.active_scans.load(Ordering::Acquire) > 0)
        {
            self.start_full_scan(roots);
        } else if !diff.removed_dirs.is_empty() {
            let scoped_dirs: Vec<PathBuf> = diff
                .removed_dirs
                .iter()
                .filter(|dir| is_under_any_root(dir, &roots))
                .cloned()
                .collect();
            if !scoped_dirs.is_empty() {
                self.spawn_targeted_rescan(scoped_dirs);
            }
        }

        Ok(diff)
    }

    /// Compiles and updates exclusion rules without pruning or triggering a local scan.
    pub fn sync_config_only(&self, next: ExclusionConfig) -> Result<()> {
        let new_matcher = Arc::new(ExclusionMatcher::compile(&next)?);
        *self.config.write() = next;
        *self.matcher.write() = new_matcher;
        Ok(())
    }

    pub(crate) fn search_engine(&self) -> &SearchEngine {
        &self.search_engine
    }

    /// Updates the paused flag (and cancels in-flight scans when pausing) without starting a
    /// scan or invoking `status_callback`.
    pub fn sync_paused_only(&self, paused: bool) {
        self.paused.swap(paused, Ordering::AcqRel);
        if paused {
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Records roots for a deferred scan to be executed when indexing is resumed.
    pub fn set_roots_pending(&self, roots: Vec<PathBuf>) {
        *self.roots.write() = dedup_roots(roots);
        self.pending_rescan.store(true, Ordering::Release);
    }

    /// Pauses or resumes background scanning and live filesystem event ingestion.
    pub fn set_paused(&self, paused: bool) {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if paused {
            if self.active_scans.load(Ordering::Acquire) > 0 {
                self.pending_rescan.store(true, Ordering::Release);
            }
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
            if prev != paused {
                notify_status(&self.status_callback);
            }
            return;
        }

        let roots = self.roots.read().clone();
        let need_rescan = if prev {
            !roots.is_empty()
                && (self.pending_rescan.swap(false, Ordering::AcqRel)
                    || self.watcher.lock().is_none()
                    || self.store.read().is_empty())
        } else {
            !roots.is_empty() && self.pending_rescan.swap(false, Ordering::AcqRel)
        };
        if need_rescan {
            let was_scanning = self.active_scans.load(Ordering::Acquire) > 0;
            self.start_full_scan(roots);
            if prev && was_scanning {
                notify_status(&self.status_callback);
            }
        } else if prev {
            notify_status(&self.status_callback);
        }
    }

    /// Returns whether indexing updates are currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Replaces the launcher app entries exposed in empty-query and `App`-category searches.
    pub fn set_apps(&self, apps: Vec<FileEntry>) {
        self.store.write().replace_apps(apps);
        self.last_updated_ts.store(now_unix_ts(), Ordering::Release);
        notify_status(&self.status_callback);
    }

    /// Returns a snapshot of current index mode, counts, and flags.
    pub fn stats(&self) -> IndexStats {
        let is_paused = self.paused.load(Ordering::Acquire);
        let is_scanning = self.active_scans.load(Ordering::Acquire) > 0;
        let store = self.store.read();
        let mode = if is_paused {
            IndexMode::Paused
        } else {
            IndexMode::FallbackDirIndex
        };
        IndexStats {
            mode,
            file_count: store.len(),
            dir_count: store.dir_count(),
            last_updated_ts: self.last_updated_ts.load(Ordering::Relaxed),
            is_paused,
            is_scanning,
        }
    }

    /// Increments and returns the latest query generation token.
    pub fn next_query_gen(&self) -> u64 {
        self.query_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Runs a cancellable search against the current index snapshot.
    pub fn search(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        if self.query_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        let store = self.store.read();
        self.search_engine
            .search(&store, query, category, limit, mru_boost, &self.query_gen, my_gen)
    }

    /// Runs a cancellable search returning `(item, score)` pairs alongside category counts.
    pub fn search_with_scores(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        if self.query_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        let store = self.store.read();
        self.search_engine.search_with_scores(
            &store,
            query,
            category,
            limit,
            mru_boost,
            &self.query_gen,
            my_gen,
        )
    }

    /// Stops background scanning and tears down the filesystem watcher.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.scan_gen.fetch_add(1, Ordering::AcqRel);
        *self.watcher.lock() = None;
    }

    /// Stops background scanning/watching and replaces the file arena with a fresh empty store
    /// (preserving launcher app entries) so heap allocations are reclaimed by the OS.
    pub fn stop_and_clear_files(&self) {
        self.stop();
        self.pending_rescan.store(false, Ordering::Release);
        let mut store = self.store.write();
        let preserved_apps = store.apps();
        let mut fresh = IndexStore::new();
        fresh.replace_apps(preserved_apps);
        *store = fresh;
        let cur_gen = self.data_gen.load(Ordering::Acquire);
        self.saved_gen.store(cur_gen, Ordering::Release);
        drop(store);
        self.last_updated_ts.store(0, Ordering::Release);
    }

    fn spawn_targeted_rescan(&self, dirs: Vec<PathBuf>) {
        let store = Arc::clone(&self.store);
        let matcher_slot = Arc::clone(&self.matcher);
        let paused = Arc::clone(&self.paused);
        let active_scans = Arc::clone(&self.active_scans);
        let stop_flag = Arc::clone(&self.stop_flag);
        let scan_gen = Arc::clone(&self.scan_gen);
        let data_gen = Arc::clone(&self.data_gen);
        let expected_gen = scan_gen.load(Ordering::Acquire);
        let last_updated_ts = Arc::clone(&self.last_updated_ts);
        let status_callback = Arc::clone(&self.status_callback);
        let configured_root_keys: Vec<String> = self
            .roots
            .read()
            .iter()
            .map(|p| normalize_root_key(p))
            .collect();

        let prev_active = active_scans.fetch_add(1, Ordering::AcqRel);
        if prev_active == 0 {
            notify_status(&self.status_callback);
        }
        let spawn_res = std::thread::Builder::new()
            .name("nianlai-index-rescan".into())
            .spawn(move || {
                let mut guard = ScanGuard {
                    active_scans,
                    status_callback,
                    merged: false,
                };
                let existing_dirs: Vec<PathBuf> =
                    dirs.into_iter().filter(|p| p.is_dir()).collect();
                if existing_dirs.is_empty() {
                    return;
                }
                let scan_matcher = Arc::clone(&matcher_slot.read());
                let scanned = parallel_walk(
                    &existing_dirs,
                    &scan_matcher,
                    &stop_flag,
                    &paused,
                    &scan_gen,
                    expected_gen,
                    Some(&configured_root_keys),
                );
                if stop_flag.load(Ordering::Acquire)
                    || paused.load(Ordering::Acquire)
                    || scan_gen.load(Ordering::Acquire) != expected_gen
                {
                    return;
                }

                let mut target = store.write();
                if stop_flag.load(Ordering::Acquire)
                    || paused.load(Ordering::Acquire)
                    || scan_gen.load(Ordering::Acquire) != expected_gen
                {
                    return;
                }
                merge_scanned_dirs(&mut target, scanned);
                let current_matcher = Arc::clone(&matcher_slot.read());
                if !Arc::ptr_eq(&scan_matcher, &current_matcher) {
                    target.prune(&current_matcher);
                }
                data_gen.fetch_add(1, Ordering::AcqRel);
                drop(target);
                last_updated_ts.store(now_unix_ts(), Ordering::Release);
                guard.merged = true;
            });

        if let Err(err) = spawn_res {
            let prev = self.active_scans.fetch_sub(1, Ordering::AcqRel);
            warn!("failed to spawn targeted rescan thread: {err}");
            if prev == 1 {
                notify_status(&self.status_callback);
            }
        }
    }

    fn attach_watcher(&self, roots: &[PathBuf]) {
        let store = Arc::clone(&self.store);
        let matcher_slot = Arc::clone(&self.matcher);
        let paused = Arc::clone(&self.paused);
        let pending_rescan = Arc::clone(&self.pending_rescan);
        let stop_flag = Arc::clone(&self.stop_flag);
        let scan_gen = Arc::clone(&self.scan_gen);
        let data_gen = Arc::clone(&self.data_gen);
        let last_updated_ts = Arc::clone(&self.last_updated_ts);
        let status_callback = Arc::clone(&self.status_callback);
        let configured_root_keys: Vec<String> =
            roots.iter().map(|p| normalize_root_key(p)).collect();

        let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let event = match res {
                Ok(ev) => ev,
                Err(err) => {
                    debug!("notify watch error: {err}");
                    return;
                }
            };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            if stop_flag.load(Ordering::Acquire) {
                return;
            }
            if paused.load(Ordering::Acquire) {
                pending_rescan.store(true, Ordering::Release);
                return;
            }
            if apply_notify_event(
                &store,
                &matcher_slot,
                &stop_flag,
                &paused,
                &scan_gen,
                Some(&data_gen),
                &configured_root_keys,
                &event,
            ) {
                last_updated_ts.store(now_unix_ts(), Ordering::Release);
                notify_status(&status_callback);
            }
        });

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(err) => {
                warn!("failed to initialize filesystem watcher: {err}");
                return;
            }
        };

        for root in roots {
            if root.is_dir()
                && let Err(err) = watcher.watch(root, RecursiveMode::Recursive)
            {
                warn!("failed to watch root {}: {err}", root.display());
            }
        }

        *self.watcher.lock() = Some(watcher);
    }
}

impl Drop for FallbackIndexEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_notify_event(
    store: &Arc<RwLock<IndexStore>>,
    matcher_slot: &Arc<RwLock<Arc<ExclusionMatcher>>>,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    data_gen: Option<&AtomicU64>,
    configured_root_keys: &[String],
    event: &Event,
) -> bool {
    match event.kind {
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            if event.paths.is_empty()
                || stop_flag.load(Ordering::Acquire)
                || paused.load(Ordering::Acquire)
            {
                return false;
            }
            let mut target = store.write();
            if stop_flag.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                return false;
            }
            let before = (target.len(), target.dir_count());
            for path in &event.paths {
                target.remove_path(path);
            }
            let changed = (target.len(), target.dir_count()) != before;
            if changed
                && let Some(dg) = data_gen
            {
                dg.fetch_add(1, Ordering::AcqRel);
            }
            changed
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() == 2 => {
            let scan_matcher = Arc::clone(&matcher_slot.read());
            let expected_gen = scan_gen.load(Ordering::Acquire);
            let is_root = is_configured_root(&event.paths[1], configured_root_keys);
            let plan = prepare_sync_path(
                &event.paths[1],
                &scan_matcher,
                stop_flag,
                paused,
                scan_gen,
                expected_gen,
                is_root,
            );
            if stop_flag.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                return false;
            }
            let mut target = store.write();
            if stop_flag.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                return false;
            }
            let before = (target.len(), target.dir_count());
            target.remove_path(&event.paths[0]);
            let removed = (target.len(), target.dir_count()) != before;
            let current_matcher = Arc::clone(&matcher_slot.read());
            let synced = apply_sync_plan(
                &mut target,
                &event.paths[1],
                plan,
                &scan_matcher,
                &current_matcher,
                is_root,
            );
            let changed = removed || synced;
            if changed
                && let Some(dg) = data_gen
            {
                dg.fetch_add(1, Ordering::AcqRel);
            }
            changed
        }
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any => {
            if event.paths.is_empty() {
                return false;
            }
            // Perform all filesystem metadata lookups and recursive directory walks
            // without holding store.write() so queries are never blocked by disk I/O.
            let scan_matcher = Arc::clone(&matcher_slot.read());
            let expected_gen = scan_gen.load(Ordering::Acquire);
            let plans: Vec<(&Path, bool, PathSyncPlan)> = event
                .paths
                .iter()
                .map(|path| {
                    let is_root = is_configured_root(path, configured_root_keys);
                    let plan = prepare_sync_path(
                        path,
                        &scan_matcher,
                        stop_flag,
                        paused,
                        scan_gen,
                        expected_gen,
                        is_root,
                    );
                    (path.as_path(), is_root, plan)
                })
                .collect();
            if stop_flag.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                return false;
            }
            let mut target = store.write();
            if stop_flag.load(Ordering::Acquire) || paused.load(Ordering::Acquire) {
                return false;
            }
            let current_matcher = Arc::clone(&matcher_slot.read());
            let mut changed = false;
            for (path, is_root, plan) in plans {
                changed |= apply_sync_plan(
                    &mut target,
                    path,
                    plan,
                    &scan_matcher,
                    &current_matcher,
                    is_root,
                );
            }
            if changed
                && let Some(dg) = data_gen
            {
                dg.fetch_add(1, Ordering::AcqRel);
            }
            changed
        }
        _ => false,
    }
}

fn prepare_sync_path(
    path: &Path,
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    is_root: bool,
) -> PathSyncPlan {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return PathSyncPlan::Remove,
    };

    if is_symlink_or_reparse(&meta) {
        return PathSyncPlan::Remove;
    }

    let name = match path.file_name().map(|s| s.to_string_lossy().into_owned()) {
        Some(n) if !n.is_empty() => n,
        _ => path.to_string_lossy().into_owned(),
    };
    let (is_hidden, is_system) = entry_attributes(&meta, &name);
    let modified_ts = meta
        .modified()
        .map(system_time_to_unix_secs)
        .unwrap_or(0);

    if meta.is_dir() {
        let excluded = if is_root {
            matcher.should_exclude_root_dir(path, &name)
        } else {
            matcher.should_exclude_dir(path, &name, is_hidden, is_system)
        };
        if excluded {
            return PathSyncPlan::Remove;
        }
        let explicit_root_keys = if is_root { None } else { Some(&[][..]) };
        let scanned = parallel_walk(
            &[path.to_path_buf()],
            matcher,
            stop_flag,
            paused,
            scan_gen,
            expected_gen,
            explicit_root_keys,
        );
        if stop_flag.load(Ordering::Acquire)
            || paused.load(Ordering::Acquire)
            || scan_gen.load(Ordering::Acquire) != expected_gen
        {
            return PathSyncPlan::Noop;
        }
        PathSyncPlan::MergeDir {
            name,
            is_hidden,
            is_system,
            scanned,
        }
    } else if meta.is_file() {
        let ext = extract_extension(&name).to_owned();
        let size_bytes = meta.len();
        if matcher.should_exclude_file(path, &name, &ext, size_bytes, is_hidden, is_system) {
            return PathSyncPlan::Remove;
        }
        let parent_dir = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        PathSyncPlan::UpsertFile(FileEntry {
            id: 0,
            category: FileCategory::from_extension(&ext, false),
            name,
            path: path.to_string_lossy().into_owned(),
            parent_dir,
            extension: ext,
            size_bytes,
            modified_ts,
            is_dir: false,
            is_hidden,
            is_system,
        })
    } else {
        PathSyncPlan::Noop
    }
}

fn apply_sync_plan(
    store: &mut IndexStore,
    path: &Path,
    plan: PathSyncPlan,
    scan_matcher: &Arc<ExclusionMatcher>,
    current_matcher: &Arc<ExclusionMatcher>,
    is_root: bool,
) -> bool {
    match plan {
        PathSyncPlan::Remove => {
            let before = (store.len(), store.dir_count());
            store.remove_path(path);
            (store.len(), store.dir_count()) != before
        }
        PathSyncPlan::UpsertFile(entry) => {
            if current_matcher.should_exclude_entry(&entry) {
                let before = (store.len(), store.dir_count());
                store.remove_path(path);
                (store.len(), store.dir_count()) != before
            } else {
                store.upsert_entry(&entry);
                true
            }
        }
        PathSyncPlan::MergeDir {
            name,
            is_hidden,
            is_system,
            scanned,
        } => {
            let matcher_changed = !Arc::ptr_eq(scan_matcher, current_matcher);
            if matcher_changed {
                let excluded = if is_root {
                    current_matcher.should_exclude_root_dir(path, &name)
                } else {
                    current_matcher.should_exclude_dir(path, &name, is_hidden, is_system)
                };
                if excluded {
                    let before = (store.len(), store.dir_count());
                    store.remove_path(path);
                    return (store.len(), store.dir_count()) != before;
                }
            }
            let had_scanned = !scanned.is_empty();
            merge_scanned_dirs(store, scanned);
            let pruned = if matcher_changed {
                store.prune(current_matcher)
            } else {
                0
            };
            had_scanned || pruned > 0
        }
        PathSyncPlan::Noop => false,
    }
}

fn parallel_walk(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    explicit_root_keys: Option<&[String]>,
) -> Vec<ScannedDir> {
    let deduped = dedup_roots(roots.to_vec());
    let collected = Mutex::new(Vec::<ScannedDir>::new());

    rayon::scope(|scope| {
        for root in &deduped {
            if stop_flag.load(Ordering::Relaxed)
                || paused.load(Ordering::Relaxed)
                || scan_gen.load(Ordering::Relaxed) != expected_gen
            {
                break;
            }
            let meta = match fs::symlink_metadata(root) {
                Ok(m) if m.is_dir() && !is_symlink_or_reparse(&m) => m,
                _ => continue,
            };
            let name = root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.to_string_lossy().into_owned());
            let (is_hidden, is_system) = entry_attributes(&meta, &name);
            let excluded = if is_explicit_root(root, explicit_root_keys) {
                matcher.should_exclude_root_dir(root, &name)
            } else {
                matcher.should_exclude_dir(root, &name, is_hidden, is_system)
            };
            if excluded {
                continue;
            }
            let modified_ts = meta
                .modified()
                .map(system_time_to_unix_secs)
                .unwrap_or(0);
            let root_clone = root.clone();
            let collected_ref = &collected;
            scope.spawn(move |s| {
                walk_dir(
                    s,
                    root_clone,
                    name,
                    modified_ts,
                    is_hidden,
                    is_system,
                    matcher,
                    collected_ref,
                    stop_flag,
                    paused,
                    scan_gen,
                    expected_gen,
                );
            });
        }
    });

    let mut dirs = collected.into_inner();
    // Comparing Path components guarantees every parent directory appears strictly before its descendants.
    dirs.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    dirs
}

#[allow(clippy::too_many_arguments)]
fn walk_dir<'scope>(
    scope: &rayon::Scope<'scope>,
    dir_path: PathBuf,
    dir_name: String,
    modified_ts: i64,
    is_hidden: bool,
    is_system: bool,
    matcher: &'scope ExclusionMatcher,
    collected: &'scope Mutex<Vec<ScannedDir>>,
    stop_flag: &'scope AtomicBool,
    paused: &'scope AtomicBool,
    scan_gen: &'scope AtomicU64,
    expected_gen: u64,
) {
    if stop_flag.load(Ordering::Relaxed)
        || paused.load(Ordering::Relaxed)
        || scan_gen.load(Ordering::Relaxed) != expected_gen
    {
        return;
    }

    let read_dir = match fs::read_dir(&dir_path) {
        Ok(rd) => rd,
        Err(err) => {
            debug!("skipping unreadable dir {}: {err}", dir_path.display());
            return;
        }
    };

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry_res in read_dir {
        if stop_flag.load(Ordering::Relaxed)
            || paused.load(Ordering::Relaxed)
            || scan_gen.load(Ordering::Relaxed) != expected_gen
        {
            return;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let child_path = entry.path();
        let meta = match fs::symlink_metadata(&child_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if is_symlink_or_reparse(&meta) {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        let (child_hidden, child_system) = entry_attributes(&meta, &name);
        let child_mtime = meta
            .modified()
            .map(system_time_to_unix_secs)
            .unwrap_or(0);

        if meta.is_dir() {
            if matcher.should_exclude_dir(&child_path, &name, child_hidden, child_system) {
                continue;
            }
            subdirs.push((child_path, name, child_mtime, child_hidden, child_system));
        } else if meta.is_file() {
            let ext = extract_extension(&name).to_owned();
            let size_bytes = meta.len();
            if matcher.should_exclude_leaf_file(
                &child_path,
                &name,
                &ext,
                size_bytes,
                child_hidden,
                child_system,
            ) {
                continue;
            }
            files.push(ScannedFile {
                category: FileCategory::from_extension(&ext, false),
                name,
                ext,
                size_bytes,
                modified_ts: child_mtime,
                is_hidden: child_hidden,
                is_system: child_system,
            });
        }
    }

    collected.lock().push(ScannedDir {
        path: dir_path,
        name: dir_name,
        modified_ts,
        is_hidden,
        is_system,
        files,
    });

    for (sub_path, sub_name, sub_mtime, sub_hidden, sub_system) in subdirs {
        scope.spawn(move |s| {
            walk_dir(
                s,
                sub_path,
                sub_name,
                sub_mtime,
                sub_hidden,
                sub_system,
                matcher,
                collected,
                stop_flag,
                paused,
                scan_gen,
                expected_gen,
            );
        });
    }
}

fn insert_scanned_dirs(store: &mut IndexStore, scanned: Vec<ScannedDir>) {
    if scanned.is_empty() {
        return;
    }
    if !store.is_empty() {
        merge_scanned_dirs(store, scanned);
        return;
    }
    for dir in scanned {
        let parent_id = match dir.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => store.ensure_dir_chain(parent),
            _ => crate::arena::NO_PARENT,
        };
        let dir_id = store.insert_dir(parent_id, &dir.name, dir.is_hidden, dir.is_system);
        store.insert_file(
            parent_id,
            &dir.name,
            "",
            FileCategory::Folder,
            0,
            dir.modified_ts,
            dir.is_hidden,
            dir.is_system,
        );
        for file in dir.files {
            store.insert_file(
                dir_id,
                &file.name,
                &file.ext,
                file.category,
                file.size_bytes,
                file.modified_ts,
                file.is_hidden,
                file.is_system,
            );
        }
    }
}

fn merge_scanned_dirs(store: &mut IndexStore, scanned: Vec<ScannedDir>) {
    if scanned.is_empty() {
        return;
    }
    let mut existing = store.alive_file_key_map();
    for dir in scanned {
        let parent_id = match dir.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => store.ensure_dir_chain(parent),
            _ => crate::arena::NO_PARENT,
        };
        let dir_id = store.insert_dir(parent_id, &dir.name, dir.is_hidden, dir.is_system);
        let dir_key = (parent_id, key_name(&dir.name), true);
        if let Some(&idx) = existing.get(&dir_key) {
            store.update_file_node(
                idx,
                "",
                FileCategory::Folder,
                0,
                dir.modified_ts,
                dir.is_hidden,
                dir.is_system,
            );
        } else {
            let new_idx = store.insert_file_with_index(
                parent_id,
                &dir.name,
                "",
                FileCategory::Folder,
                0,
                dir.modified_ts,
                dir.is_hidden,
                dir.is_system,
            );
            existing.insert(dir_key, new_idx);
        }

        for file in dir.files {
            let file_key = (dir_id, key_name(&file.name), false);
            if let Some(&idx) = existing.get(&file_key) {
                store.update_file_node(
                    idx,
                    &file.ext,
                    file.category,
                    file.size_bytes,
                    file.modified_ts,
                    file.is_hidden,
                    file.is_system,
                );
            } else {
                let new_idx = store.insert_file_with_index(
                    dir_id,
                    &file.name,
                    &file.ext,
                    file.category,
                    file.size_bytes,
                    file.modified_ts,
                    file.is_hidden,
                    file.is_system,
                );
                existing.insert(file_key, new_idx);
            }
        }
    }
}

#[cfg(windows)]
fn entry_attributes(meta: &Metadata, _name: &str) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    let attrs = meta.file_attributes();
    (
        (attrs & FILE_ATTRIBUTE_HIDDEN) != 0,
        (attrs & FILE_ATTRIBUTE_SYSTEM) != 0,
    )
}

#[cfg(not(windows))]
fn entry_attributes(_meta: &Metadata, name: &str) -> (bool, bool) {
    (name.starts_with('.'), false)
}

#[cfg(windows)]
fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn extract_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => &name[idx + 1..],
        _ => "",
    }
}

fn system_time_to_unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(|e| -(e.duration().as_secs() as i64))
}

fn is_same_or_descendant(candidate_norm: &str, ancestor_norm: &str) -> bool {
    if candidate_norm == ancestor_norm {
        return true;
    }
    candidate_norm
        .strip_prefix(ancestor_norm)
        .is_some_and(|rest| ancestor_norm.ends_with('/') || rest.starts_with('/'))
}

fn is_under_any_root(dir: &Path, roots: &[PathBuf]) -> bool {
    let dir_norm = normalize_path_for_match(dir);
    roots.iter().any(|root| {
        let root_norm = normalize_path_for_match(root);
        is_same_or_descendant(&dir_norm, &root_norm)
    })
}

fn is_configured_root(path: &Path, configured_root_keys: &[String]) -> bool {
    if configured_root_keys.is_empty() {
        return false;
    }
    let key = normalize_root_key(path);
    configured_root_keys.iter().any(|k| k == &key)
}

fn is_explicit_root(root: &Path, explicit_root_keys: Option<&[String]>) -> bool {
    match explicit_root_keys {
        None => true,
        Some(keys) => is_configured_root(root, keys),
    }
}

fn normalize_root_key(path: &Path) -> String {
    let is_link = fs::symlink_metadata(path).is_ok_and(|m| is_symlink_or_reparse(&m));
    let resolved = if !is_link && let Ok(canon) = fs::canonicalize(path) {
        canon
    } else {
        let mut cleaned = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !matches!(
                        cleaned.components().next_back(),
                        Some(Component::Prefix(_)) | Some(Component::RootDir) | None
                    ) {
                        cleaned.pop();
                    }
                }
                other => cleaned.push(other.as_os_str()),
            }
        }
        cleaned
    };

    let s = resolved.to_string_lossy();
    let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        s.into_owned()
    };
    normalize_dir_key(&stripped)
}

fn dedup_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    if roots.len() <= 1 {
        return roots;
    }
    let mut keyed: Vec<(usize, String, PathBuf)> = roots
        .into_iter()
        .enumerate()
        .map(|(idx, p)| {
            let key = normalize_root_key(&p);
            (idx, key, p)
        })
        .collect();
    keyed.sort_by(|a, b| a.1.len().cmp(&b.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut kept: Vec<(usize, String, PathBuf)> = Vec::with_capacity(keyed.len());
    for entry in keyed {
        if entry.1.is_empty() {
            continue;
        }
        if kept.iter().any(|(_, anc, _)| is_same_or_descendant(&entry.1, anc)) {
            continue;
        }
        kept.push(entry);
    }
    kept.sort_by_key(|(idx, _, _)| *idx);
    kept.into_iter().map(|(_, _, p)| p).collect()
}

fn now_unix_ts() -> i64 {
    system_time_to_unix_secs(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclusion::ExclusionConfig;

    #[test]
    fn dedup_roots_drops_duplicates_and_children_preserving_siblings() {
        let tmp = tempfile::TempDir::new().unwrap();
        let work = tmp.path().join("Work");
        let sub = work.join("Sub");
        let sibling = tmp.path().join("Work2");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let deduped = dedup_roots(vec![sub.clone(), work.clone(), sibling.clone(), work.clone()]);
        assert_eq!(deduped, vec![work.clone(), sibling.clone()]);

        // Lexical fallback for non-existent overlapping paths and drive roots.
        let fake_parent = PathBuf::from(r"D:\Work");
        let fake_child = PathBuf::from(r"d:/work/nested/child");
        let fake_sibling = PathBuf::from(r"D:\Work2");
        assert_eq!(
            dedup_roots(vec![fake_child, fake_parent.clone(), fake_sibling.clone()]),
            vec![fake_parent, fake_sibling]
        );
        assert_eq!(
            dedup_roots(vec![
                PathBuf::from(r"D:\Work"),
                PathBuf::from(r"D:\"),
                PathBuf::from("d:/"),
                PathBuf::from(r"\\?\D:\"),
            ]),
            vec![PathBuf::from(r"D:\")]
        );
    }

    #[test]
    fn active_scan_counter_stays_positive_while_overlapping_guards_live() {
        let active_scans = Arc::new(AtomicUsize::new(0));
        let callback_hits = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&callback_hits);
        let status_callback: Arc<Mutex<Option<StatusCallback>>> =
            Arc::new(Mutex::new(Some(Arc::new(move || {
                cb_counter.fetch_add(1, Ordering::AcqRel);
            }))));

        active_scans.fetch_add(1, Ordering::AcqRel);
        let guard1 = ScanGuard {
            active_scans: Arc::clone(&active_scans),
            status_callback: Arc::clone(&status_callback),
            merged: false,
        };
        assert!(active_scans.load(Ordering::Acquire) > 0);

        active_scans.fetch_add(1, Ordering::AcqRel);
        let guard2 = ScanGuard {
            active_scans: Arc::clone(&active_scans),
            status_callback: Arc::clone(&status_callback),
            merged: true,
        };
        assert_eq!(active_scans.load(Ordering::Acquire), 2);

        drop(guard1);
        assert!(active_scans.load(Ordering::Acquire) > 0);
        assert_eq!(callback_hits.load(Ordering::Acquire), 0);

        drop(guard2);
        assert_eq!(active_scans.load(Ordering::Acquire), 0);
        assert_eq!(callback_hits.load(Ordering::Acquire), 1);
    }

    #[test]
    fn apply_notify_event_removes_stale_entry_replaced_by_symlink_or_junction() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target_file = tmp.path().join("target.txt");
        let tracked_file = tmp.path().join("tracked.txt");
        let target_dir = tmp.path().join("target_dir");
        let tracked_dir = tmp.path().join("tracked_dir");
        fs::write(&target_file, b"target").unwrap();
        fs::write(&tracked_file, b"original").unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&tracked_dir).unwrap();
        fs::write(tracked_dir.join("inside.txt"), b"inside").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let matcher = Arc::new(ExclusionMatcher::compile(&cfg).unwrap());
        let mut initial = IndexStore::new();
        sync_scan_into_store(&[tmp.path().to_path_buf()], &matcher, &mut initial);
        let store = Arc::new(RwLock::new(initial));
        let matcher_slot = Arc::new(RwLock::new(matcher));
        let stop_flag = AtomicBool::new(false);
        let paused = AtomicBool::new(false);
        let scan_gen = AtomicU64::new(0);

        // tmp dir + target.txt + tracked.txt + target_dir + tracked_dir + inside.txt
        assert_eq!(store.read().len(), 6);

        // Replace tracked_dir with a reparse point (Windows directory junction / Unix dir symlink)
        // which works without elevated symlink privileges on Windows.
        fs::remove_dir_all(&tracked_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &tracked_dir.to_string_lossy(),
                    &target_dir.to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed with {status}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target_dir, &tracked_dir).unwrap();
        }
        let dir_meta = fs::symlink_metadata(&tracked_dir).unwrap();
        assert!(is_symlink_or_reparse(&dir_meta));

        let dir_event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(tracked_dir.clone());
        assert!(apply_notify_event(
            &store,
            &matcher_slot,
            &stop_flag,
            &paused,
            &scan_gen,
            None,
            &[],
            &dir_event,
        ));
        // tracked_dir and inside.txt removed from index even though tracked_dir exists as junction.
        assert_eq!(store.read().len(), 4);
        let _ = fs::remove_dir(&tracked_dir);

        // Also test regular file replaced by file symlink when the host permits creating symlinks.
        fs::remove_file(&tracked_file).unwrap();
        let link_res = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&target_file, &tracked_file)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target_file, &tracked_file)
            }
        };
        match link_res {
            Ok(()) => {
                let file_meta = fs::symlink_metadata(&tracked_file).unwrap();
                assert!(is_symlink_or_reparse(&file_meta));
                let file_event =
                    Event::new(EventKind::Modify(ModifyKind::Any)).add_path(tracked_file);
                assert!(apply_notify_event(
                    &store,
                    &matcher_slot,
                    &stop_flag,
                    &paused,
                    &scan_gen,
                    None,
                    &[],
                    &file_event,
                ));
                assert_eq!(store.read().len(), 3);
            }
            #[cfg(windows)]
            Err(err) if err.raw_os_error() == Some(1314) => {
                eprintln!(
                    "note: skipped file symlink sub-assertion (ERROR_PRIVILEGE_NOT_HELD / 1314); junction reparse-point check passed"
                );
            }
            Err(err) => panic!("could not create symlink for test: {err}"),
        }
    }
}
