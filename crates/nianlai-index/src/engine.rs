//! Parallel directory fallback scanner, live `notify` watcher, and engine facade.

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{SystemTime, UNIX_EPOCH};

use nianlai_ext_sdk::{FileCategory, FileEntry, Result, SearchResultItem};

use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use tracing::{debug, warn};

use crate::arena::{CategoryCounts, IndexMode, IndexStats, IndexStore};
use crate::exclusion::{
    ExclusionConfig, ExclusionMatcher, RuleDiff, normalize_dir_key, normalize_path_for_match,
};
use crate::root_delta::{RootChangeOutcome, ScanRegion, plan_root_change};
use crate::search::SearchEngine;
use crate::snapshot::{
    DecodeOutcome, SnapshotLoadStatus, decode_snapshot, encode_snapshot, exclusion_config_hash,
    normalize_root_set,
};

#[cfg(windows)]
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
#[cfg(windows)]
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

struct ScannedFile {
    created_ts: Option<u64>,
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
    UpsertFile(FileEntry, Option<u64>),
    MergeDir(Vec<ScannedDir>),
    Noop,
}

/// Scans `roots` in parallel using `rayon::scope` + `std::fs::read_dir` into `store`.
///
/// Excluded directories are pruned immediately without descending into their subtrees.
pub fn sync_scan_into_store(roots: &[PathBuf], matcher: &ExclusionMatcher, store: &mut IndexStore) {
    for root in dedup_roots(roots.to_vec()) {
        store.add_explicit_root(&root);
    }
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
    complete_roots: Arc<RwLock<Vec<PathBuf>>>,
    snapshot_volume_keys: RwLock<Vec<String>>,
    search_engine: SearchEngine,
    // Serializes root, rule and pause transitions. Worker commits use store.write().
    lifecycle: Mutex<()>,
    watcher: Mutex<Option<WatchSession>>,
    persist_lock: Mutex<()>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    snapshot_callback: Arc<Mutex<Option<SnapshotCallback>>>,
    #[cfg(test)]
    scan_gate: Mutex<Option<TestScanGate>>,
}

#[cfg(test)]
type TestScanGate = (mpsc::Sender<Vec<PathBuf>>, mpsc::Receiver<()>);

#[cfg(test)]
pub(crate) struct ScanTestControl {
    pub entered: mpsc::Receiver<Vec<PathBuf>>,
    pub release: mpsc::Sender<()>,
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
            complete_roots: Arc::new(RwLock::new(Vec::new())),
            snapshot_volume_keys: RwLock::new(Vec::new()),
            #[cfg(test)]
            scan_gate: Mutex::new(None),
            search_engine: SearchEngine::new(),
            lifecycle: Mutex::new(()),
            watcher: Mutex::new(None),
            persist_lock: Mutex::new(()),
            status_callback: Arc::new(Mutex::new(None)),
            snapshot_callback: Arc::new(Mutex::new(None)),
        })
    }

    /// Registers a callback invoked whenever index status, scanning state, or counts change.
    pub fn set_status_callback(&self, cb: StatusCallback) {
        *self.status_callback.lock() = Some(cb);
    }

    #[cfg(test)]
    pub(crate) fn gate_next_scan_test(&self) -> ScanTestControl {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *self.scan_gate.lock() = Some((entered_tx, release_rx));
        ScanTestControl { entered, release }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_scan_test(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.set_status_callback(Arc::new(move || {
            let _ = tx.try_send(());
        }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.stats().is_scanning {
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("scan did not finish");
        }
    }

    /// Registers a callback invoked off-lock when the persisted cache needs updating.
    pub fn set_snapshot_callback(&self, cb: SnapshotCallback) {
        *self.snapshot_callback.lock() = Some(cb);
    }

    /// Whether changes have not yet been durably stored.
    pub fn is_snapshot_dirty(&self) -> bool {
        self.data_gen.load(Ordering::Acquire) != self.saved_gen.load(Ordering::Acquire)
    }

    /// Exports bytes without acknowledging a durable write.
    pub fn export_snapshot_bytes(&self) -> Result<Option<Vec<u8>>> {
        self.capture_snapshot().map(|(_, bytes)| bytes)
    }

    fn capture_snapshot(&self) -> Result<(u64, Option<Vec<u8>>)> {
        let (generation, saved_at_ts, roots, hash, snapshot, volume_keys) = {
            let store = self.store.read();
            let generation = self.data_gen.load(Ordering::Acquire);
            let roots = self.roots.read().clone();
            // A relaxed rule may allow entries absent from this generation. Never
            // publish a partial index with the new configuration's fingerprint.
            if self.pending_rescan.load(Ordering::Acquire) || roots.is_empty() || store.is_empty() {
                return Ok((generation, None));
            }
            (
                generation,
                self.last_updated_ts.load(Ordering::Acquire),
                roots,
                exclusion_config_hash(&self.config.read()),
                store.export_snapshot()?,
                self.snapshot_volume_keys.read().clone(),
            )
        };
        Ok((
            generation,
            encode_snapshot(saved_at_ts, &roots, hash, snapshot, volume_keys)?,
        ))
    }

    /// Serializes writes, acknowledging only the captured generation on success.
    /// The writer deletes a stale cache on None, including after roots are cleared.
    pub fn persist_snapshot(&self, write: impl FnOnce(Option<&[u8]>) -> Result<()>) -> Result<()> {
        let _writer = self.persist_lock.lock();
        if !self.is_snapshot_dirty() {
            return Ok(());
        }
        let (generation, bytes) = self.capture_snapshot()?;
        write(bytes.as_deref())?;
        self.saved_gen.fetch_max(generation, Ordering::AcqRel);
        Ok(())
    }

    pub(crate) fn set_snapshot_volume_keys(&self, mut keys: Vec<String>) {
        keys.sort_unstable();
        keys.dedup();
        let _store = self.store.write();
        *self.snapshot_volume_keys.write() = keys;
    }

    /// Hydrates a validated cache before attaching the generation's watcher.
    pub fn load_snapshot_bytes(
        &self,
        bytes: &[u8],
        expected_roots: &[PathBuf],
    ) -> Result<SnapshotLoadStatus> {
        let life = self.lifecycle.lock();
        let writer = self.persist_lock.lock();
        let (file_count, dir_count, saved_at_ts) = {
            let mut store = self.store.write();
            let payload = match decode_snapshot(
                bytes,
                expected_roots,
                &self.config.read(),
                &self.snapshot_volume_keys.read(),
            ) {
                DecodeOutcome::Payload(p) => p,
                DecodeOutcome::MismatchedConfig => {
                    return Ok(SnapshotLoadStatus::MismatchedConfig);
                }
                DecodeOutcome::InvalidOrCorrupt => {
                    return Ok(SnapshotLoadStatus::InvalidOrCorrupt);
                }
            };
            let saved_at_ts = payload.saved_at_ts;
            let (_, dir_count) = match store.load_snapshot(payload.store) {
                Ok(counts) => counts,
                Err(err) => {
                    warn!("rejected corrupt index snapshot: {err}");
                    return Ok(SnapshotLoadStatus::InvalidOrCorrupt);
                }
            };
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
            self.watcher.lock().take();
            self.pending_rescan.store(false, Ordering::Release);
            let roots = dedup_roots(expected_roots.to_vec());
            store.set_explicit_roots(&roots);
            *self.complete_roots.write() = roots.clone();
            *self.roots.write() = roots;
            let cur_gen = self.data_gen.fetch_add(1, Ordering::AcqRel) + 1;
            self.saved_gen.store(cur_gen, Ordering::Release);
            self.last_updated_ts.store(saved_at_ts, Ordering::Release);
            (store.file_count(), dir_count, saved_at_ts)
        };

        drop(writer);
        drop(life);
        notify_status(&self.status_callback);
        Ok(SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            saved_at_ts,
        })
    }

    /// Starts a background scan and queues watcher events before traversal.
    pub fn start_full_scan(&self, roots: Vec<PathBuf>) {
        let life = self.lifecycle.lock();
        let invalidate = self.start_locked(dedup_roots(roots));
        drop(life);
        notify_status(&self.status_callback);
        if invalidate {
            notify_snapshot(&self.snapshot_callback);
        }
    }

    /// Reconciles coverage without clearing entries under unchanged roots.
    pub fn apply_roots(&self, roots: Vec<PathBuf>) -> RootChangeOutcome {
        let life = self.lifecycle.lock();
        let delta = plan_root_change(&self.roots.read(), &roots);
        if !delta.changed && !self.stop_flag.load(Ordering::Acquire) {
            return RootChangeOutcome {
                pending: self.pending_rescan.load(Ordering::Acquire),
                ..Default::default()
            };
        }
        let roots = delta.roots;
        let mut regions = plan_root_change(&self.complete_roots.read(), &roots).scan;
        // A nested root may have been pruned as part of its previous parent's
        // traversal. Recheck newly explicit roots without an indexed directory.
        {
            let mut store = self.store.write();
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
            self.stop_flag.store(false, Ordering::Release);
            store.retain_roots(&roots);
            store.prune(&self.matcher.read());
            for root in &roots {
                let key = normalize_root_key(root);
                if !regions.iter().any(|r| normalize_root_key(&r.root) == key)
                    && !self.matcher.read().should_exclude_root_dir(
                        root,
                        &root.file_name().unwrap_or_default().to_string_lossy(),
                    )
                    && !store
                        .dir_id_by_path(&key)
                        .is_some_and(|id| store.dirs()[id as usize].alive)
                {
                    regions.push(ScanRegion {
                        root: root.clone(),
                        skip_subtrees: Vec::new(),
                    });
                }
            }
            let retained = intersect_roots(&self.complete_roots.read(), &roots);
            *self.complete_roots.write() = retained;
            *self.roots.write() = roots.clone();
            self.pending_rescan
                .store(!regions.is_empty(), Ordering::Release);
            self.data_gen.fetch_add(1, Ordering::AcqRel);
            self.last_updated_ts.store(
                if roots.is_empty() { 0 } else { now_unix_ts() },
                Ordering::Release,
            );
            self.next_query_gen();
        }
        let pending = !regions.is_empty();
        let paused = self.paused.load(Ordering::Acquire);
        let scheduled_regions = if paused { 0 } else { regions.len() };
        if !paused {
            self.start_worker(roots, Some(regions));
        }
        drop(life);
        notify_status(&self.status_callback);
        if !pending {
            notify_snapshot(&self.snapshot_callback);
        }
        RootChangeOutcome {
            changed: delta.changed,
            scheduled_regions,
            pending,
        }
    }

    fn start_locked(&self, roots: Vec<PathBuf>) -> bool {
        let changed = normalize_root_set(&self.roots.read()) != normalize_root_set(&roots);
        {
            let mut store = self.store.write();
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
            self.stop_flag.store(false, Ordering::Release);
            if changed || roots.is_empty() {
                store.retain_roots(&roots);
                store.prune(&self.matcher.read());
                self.complete_roots.write().clear();
                self.data_gen.fetch_add(1, Ordering::AcqRel);
                self.last_updated_ts.store(0, Ordering::Release);
                self.pending_rescan
                    .store(!roots.is_empty(), Ordering::Release);
            }
            *self.roots.write() = roots.clone();
        }
        if roots.is_empty() || self.paused.load(Ordering::Acquire) {
            self.watcher.lock().take();
            return changed || roots.is_empty();
        }
        self.start_worker(roots, None);
        false
    }

    fn start_worker(&self, roots: Vec<PathBuf>, regions: Option<Vec<ScanRegion>>) {
        if roots.is_empty() {
            self.watcher.lock().take();
            return;
        }
        let generation = self.scan_gen.load(Ordering::Acquire);
        let worker = ScanWorker::new(self, generation, roots);
        let (session, events) = WatchSession::new(&worker.roots);
        let queue = session.queue.clone();
        let previous = self.watcher.lock().replace(session);
        let queued = previous.map(|previous| {
            let WatchSession {
                _watcher, queue, ..
            } = previous;
            drop(_watcher);
            std::mem::take(&mut *queue.lock())
        });
        let guard = worker.scan_guard();
        #[cfg(test)]
        let gate = self.scan_gate.lock().take();
        if let Err(err) = std::thread::Builder::new()
            .name("nianlai-index-scan".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(gate) = gate {
                    let paths = regions.as_ref().map_or_else(
                        || worker.roots.clone(),
                        |regions| regions.iter().map(|region| region.root.clone()).collect(),
                    );
                    let _ = gate.0.send(paths);
                    let _ = gate.1.recv_timeout(std::time::Duration::from_secs(10));
                }
                match regions {
                    Some(regions) => worker.scan_regions(regions, &queue, queued, guard),
                    None => worker.scan(None, guard),
                }
                while events.recv().is_ok() && !worker.cancelled() {
                    let batch = std::mem::take(&mut *queue.lock());
                    worker.process(batch);
                }
            })
        {
            self.watcher.lock().take();
            warn!("failed to spawn index worker: {err}");
        }
    }

    /// Prune restrictions immediately. Queue relaxed directory rules on the
    /// same worker as filesystem updates so a scan cannot overwrite an event.
    pub fn apply_exclusion_config(&self, next: ExclusionConfig) -> Result<RuleDiff> {
        let matcher = Arc::new(ExclusionMatcher::compile(&next)?);
        let life = self.lifecycle.lock();
        let roots = self.roots.read().clone();
        let (diff, changed, restart) = {
            let mut store = self.store.write();
            let mut config = self.config.write();
            let mut diff = config.diff(&next);
            let changed = exclusion_config_hash(&config) != exclusion_config_hash(&next);
            *config = next;
            *self.matcher.write() = Arc::clone(&matcher);
            if diff.has_additions {
                diff.newly_excluded_count = store.prune(&matcher);
            }
            let restart = self.active_scans.load(Ordering::Acquire) > 0;
            if diff.has_removals && !roots.is_empty() {
                if restart {
                    self.scan_gen.fetch_add(1, Ordering::AcqRel);
                }
                self.pending_rescan.store(true, Ordering::Release);
            }
            if changed {
                self.data_gen.fetch_add(1, Ordering::AcqRel);
                self.last_updated_ts.store(now_unix_ts(), Ordering::Release);
            }
            (diff, changed, restart)
        };
        if diff.has_removals
            && !roots.is_empty()
            && !self.paused.load(Ordering::Acquire)
            && !self.stop_flag.load(Ordering::Acquire)
        {
            let targeted = !diff.needs_full_rescan
                && !restart
                && self.watcher.lock().as_ref().is_some_and(|watch| {
                    watch.rescan(
                        intersect_roots(&diff.removed_dirs, &roots),
                        ScanGuard::new(self),
                    )
                });
            if !targeted {
                self.start_locked(roots);
            }
        }
        drop(life);
        if changed {
            notify_status(&self.status_callback);
            if !diff.has_removals {
                notify_snapshot(&self.snapshot_callback);
            }
        }
        Ok(diff)
    }

    /// Updates the empty local fallback configuration in service mode.
    pub fn sync_config_only(&self, next: ExclusionConfig) -> Result<()> {
        let matcher = Arc::new(ExclusionMatcher::compile(&next)?);
        let _life = self.lifecycle.lock();
        let _store = self.store.write();
        *self.config.write() = next;
        *self.matcher.write() = matcher;
        Ok(())
    }

    pub(crate) fn search_engine(&self) -> &SearchEngine {
        &self.search_engine
    }

    pub fn sync_paused_only(&self, paused: bool) {
        let _life = self.lifecycle.lock();
        self.pause_locked(paused);
    }

    fn pause_locked(&self, paused: bool) -> bool {
        let _store = self.store.write();
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if paused {
            self.scan_gen.fetch_add(1, Ordering::AcqRel);
            self.watcher.lock().take();
        }
        prev != paused
    }

    /// Defer the root scan until the caller resumes indexing.
    pub fn set_roots_pending(&self, roots: Vec<PathBuf>) {
        let life = self.lifecycle.lock();
        self.pause_locked(true);
        let invalidate = self.start_locked(dedup_roots(roots));
        drop(life);
        notify_status(&self.status_callback);
        if invalidate {
            notify_snapshot(&self.snapshot_callback);
        }
    }

    /// Always refresh after a pause, including events not delivered by the OS.
    pub fn set_paused(&self, paused: bool) {
        let life = self.lifecycle.lock();
        if !self.pause_locked(paused) {
            return;
        }
        if !paused {
            let roots = self.roots.read().clone();
            if !roots.is_empty() {
                self.start_locked(roots);
            }
        }
        drop(life);
        notify_status(&self.status_callback);
    }

    /// Returns whether indexing updates are currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Replaces the launcher app entries exposed in empty-query and `App`-category searches.
    pub fn set_apps(&self, apps: Vec<FileEntry>) {
        self.set_launcher_apps(apps.into_iter().map(crate::LauncherApp::File).collect());
    }

    pub fn set_launcher_apps(&self, apps: Vec<crate::LauncherApp>) {
        self.store.write().replace_launcher_apps(apps);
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
            file_count: store.file_count(),
            dir_count: store.dir_count(),
            last_updated_ts: self.last_updated_ts.load(Ordering::Relaxed),
            is_paused,
            is_scanning,
            app_count: store.apps_slice().len(),
            offline_roots: 0,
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
        self.search_with_cancellation(query, category, limit, mru_boost, &self.query_gen, my_gen)
    }

    pub(crate) fn search_with_cancellation(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        cancel: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        if cancel.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        let store = self.store.read();
        self.search_engine
            .search(&store, query, category, limit, mru_boost, cancel, my_gen)
    }

    /// Holds a stable read view for ranked and paginated requests.
    pub fn with_store<T>(&self, f: impl FnOnce(&IndexStore) -> T) -> T {
        f(&self.store.read())
    }

    pub fn data_revision(&self) -> u64 {
        self.data_gen.load(Ordering::Acquire)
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

    /// Cancel workers and wait for in-progress commits to leave the store.
    pub fn stop(&self) {
        let _life = self.lifecycle.lock();
        self.stop_locked();
        self.status_callback.lock().take();
        self.snapshot_callback.lock().take();
    }

    fn stop_locked(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.scan_gen.fetch_add(1, Ordering::AcqRel);
        self.next_query_gen();
        self.watcher.lock().take();
        drop(self.store.write());
    }

    /// Release local file storage in service mode, retaining launcher entries.
    pub fn stop_and_clear_files(&self) {
        let _life = self.lifecycle.lock();
        self.stop_locked();
        let mut store = self.store.write();
        let apps = store.apps_slice().to_vec();
        *store = IndexStore::new();
        store.replace_launcher_apps(apps);
        self.roots.write().clear();
        self.complete_roots.write().clear();
        self.pending_rescan.store(false, Ordering::Release);
        let generation = self.data_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.saved_gen.store(generation, Ordering::Release);
        self.last_updated_ts.store(0, Ordering::Release);
    }
}

impl Drop for FallbackIndexEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

impl ScanGuard {
    fn new(engine: &FallbackIndexEngine) -> Self {
        engine.active_scans.fetch_add(1, Ordering::AcqRel);
        Self {
            active_scans: engine.active_scans.clone(),
            status_callback: engine.status_callback.clone(),
            merged: false,
        }
    }
}

#[derive(Default)]
struct PendingEvents {
    paths: HashSet<PathBuf>,
    // A remove followed by a create at the same path must also drop children
    // that existed only in the old directory.
    removed: HashSet<PathBuf>,
    additions: HashSet<PathBuf>,
    rescan: Option<(Vec<PathBuf>, ScanGuard)>,
    overflow: bool,
}

impl PendingEvents {
    fn push(&mut self, event: notify::Result<notify::Event>) {
        const MAX_PENDING: usize = 8192;
        if self.overflow {
            return;
        }
        match event {
            Ok(e) if !e.need_rescan() && !e.paths.is_empty() => {
                // Reconcile the final on-disk state, including both sides of a rename.
                match e.kind {
                    EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                        self.removed.extend(e.paths.iter().cloned());
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                        self.removed.insert(e.paths[0].clone());
                        self.additions.extend(e.paths.iter().skip(1).cloned());
                    }
                    EventKind::Create(_)
                    | EventKind::Modify(ModifyKind::Name(_))
                    | EventKind::Any => {
                        self.additions.extend(e.paths.iter().cloned());
                    }
                    _ => {}
                }
                self.paths.extend(e.paths);
                if self.paths.len() <= MAX_PENDING {
                    return;
                }
            }
            Err(err) => debug!("notify watch error: {err}"),
            _ => {}
        }
        self.paths.clear();
        self.removed.clear();
        self.additions.clear();
        self.overflow = true;
    }
}

struct WatchSession {
    _watcher: Option<RecommendedWatcher>,
    queue: Arc<Mutex<PendingEvents>>,
    wake: SyncSender<()>,
}

impl WatchSession {
    fn new(roots: &[PathBuf]) -> (Self, mpsc::Receiver<()>) {
        let (wake, events) = mpsc::sync_channel(1);
        let queue = Arc::new(Mutex::new(PendingEvents::default()));
        let wake_worker = wake.clone();
        let pending = queue.clone();
        let watcher =
            match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event
                    .as_ref()
                    .is_ok_and(|e| matches!(e.kind, EventKind::Access(_)))
                {
                    return;
                }
                pending.lock().push(event);
                let _ = wake_worker.try_send(());
            }) {
                Ok(mut watcher) => {
                    for root in roots {
                        if root.is_dir()
                            && let Err(err) = watcher.watch(root, RecursiveMode::Recursive)
                        {
                            warn!("failed to watch root {}: {err}", root.display());
                        }
                    }
                    Some(watcher)
                }
                Err(err) => {
                    warn!("failed to initialize filesystem watcher: {err}");
                    None
                }
            };
        (
            Self {
                _watcher: watcher,
                queue,
                wake,
            },
            events,
        )
    }

    fn rescan(&self, dirs: Vec<PathBuf>, guard: ScanGuard) -> bool {
        self.queue.lock().rescan = Some((dirs, guard));
        !matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    }
}

/// A single ordered consumer per root generation. Watcher callbacks only enqueue
/// paths, including while the initial traversal or a targeted rescan is running.
struct ScanWorker {
    roots: Vec<PathBuf>,
    complete_roots: Arc<RwLock<Vec<PathBuf>>>,
    keys: Vec<String>,
    generation: u64,
    store: Arc<RwLock<IndexStore>>,
    matcher: Arc<RwLock<Arc<ExclusionMatcher>>>,
    paused: Arc<AtomicBool>,
    pending_rescan: Arc<AtomicBool>,
    active_scans: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
    scan_gen: Arc<AtomicU64>,
    data_gen: Arc<AtomicU64>,
    last_updated_ts: Arc<AtomicI64>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    snapshot_callback: Arc<Mutex<Option<SnapshotCallback>>>,
}

impl ScanWorker {
    fn new(engine: &FallbackIndexEngine, generation: u64, roots: Vec<PathBuf>) -> Self {
        Self {
            keys: roots.iter().map(|p| normalize_path_for_match(p)).collect(),
            roots,
            complete_roots: engine.complete_roots.clone(),
            generation,
            store: engine.store.clone(),
            matcher: engine.matcher.clone(),
            paused: engine.paused.clone(),
            pending_rescan: engine.pending_rescan.clone(),
            active_scans: engine.active_scans.clone(),
            stop_flag: engine.stop_flag.clone(),
            scan_gen: engine.scan_gen.clone(),
            data_gen: engine.data_gen.clone(),
            last_updated_ts: engine.last_updated_ts.clone(),
            status_callback: engine.status_callback.clone(),
            snapshot_callback: engine.snapshot_callback.clone(),
        }
    }

    fn cancelled(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.scan_gen.load(Ordering::Acquire) != self.generation
    }

    fn scan_guard(&self) -> ScanGuard {
        self.active_scans.fetch_add(1, Ordering::AcqRel);
        ScanGuard {
            active_scans: self.active_scans.clone(),
            status_callback: self.status_callback.clone(),
            merged: false,
        }
    }

    fn scan_regions(
        &self,
        regions: Vec<ScanRegion>,
        queue: &Mutex<PendingEvents>,
        previous: Option<PendingEvents>,
        mut guard: ScanGuard,
    ) {
        let mut complete = true;
        let matcher = self.matcher.read().clone();
        for region in regions {
            if self.cancelled() {
                return;
            }
            let skip: HashSet<_> = region
                .skip_subtrees
                .iter()
                .map(|p| normalize_root_key(p))
                .collect();
            let failed = AtomicBool::new(false);
            let scanned = parallel_walk_with_options(
                &[region.root],
                &matcher,
                &self.stop_flag,
                &self.paused,
                &self.scan_gen,
                self.generation,
                Some(&self.keys),
                &skip,
                Some(&failed),
            );
            complete &= !failed.load(Ordering::Relaxed);
            for dir in scanned {
                let mut store = self.store.write();
                if self.cancelled() {
                    return;
                }
                merge_scanned_dirs(&mut store, vec![dir]);
                let current = self.matcher.read().clone();
                if !Arc::ptr_eq(&matcher, &current) {
                    store.prune(&current);
                }
                self.mark_changed();
            }
        }
        if let Some(previous) = previous {
            self.process(previous);
        }
        let queued = std::mem::take(&mut *queue.lock());
        self.process(queued);
        {
            let _store = self.store.write();
            if self.cancelled() {
                return;
            }
            if complete {
                *self.complete_roots.write() = self.roots.clone();
            }
            self.pending_rescan.store(!complete, Ordering::Release);
        }
        guard.merged = true;
        if complete {
            notify_snapshot(&self.snapshot_callback);
        }
    }

    fn scan(&self, scoped: Option<Vec<PathBuf>>, mut guard: ScanGuard) {
        if self.cancelled() {
            return;
        }
        let matcher = self.matcher.read().clone();
        let scoped = scoped.map(|mut dirs| {
            dirs.retain(|p| self.ancestors_allowed(p, &matcher));
            dirs
        });
        let scanned = parallel_walk(
            scoped.as_ref().unwrap_or(&self.roots),
            &matcher,
            &self.stop_flag,
            &self.paused,
            &self.scan_gen,
            self.generation,
            Some(&self.keys),
        );
        if self.cancelled() {
            return;
        }
        let mut target = if scoped.is_some() {
            let mut target = self.store.write();
            if self.cancelled() {
                return;
            }
            merge_scanned_dirs(&mut target, scanned);
            target
        } else {
            let mut fresh = IndexStore::new();
            fresh.set_explicit_roots(&self.roots);
            insert_scanned_dirs(&mut fresh, scanned);
            let mut target = self.store.write();
            if self.cancelled() {
                return;
            }
            fresh.replace_launcher_apps(target.apps_slice().to_vec());
            *target = fresh;
            target
        };
        let current = self.matcher.read().clone();
        if !Arc::ptr_eq(&matcher, &current) {
            target.prune(&current);
        }
        *self.complete_roots.write() = self.roots.clone();
        self.pending_rescan.store(false, Ordering::Release);
        self.mark_changed();
        drop(target);
        guard.merged = true;
        notify_snapshot(&self.snapshot_callback);
    }

    fn mark_changed(&self) {
        self.last_updated_ts.store(now_unix_ts(), Ordering::Release);
        self.data_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn process(&self, batch: PendingEvents) {
        if batch.overflow {
            let guard = batch
                .rescan
                .map(|(_, guard)| guard)
                .unwrap_or_else(|| self.scan_guard());
            self.scan(None, guard);
            return;
        }
        if let Some((dirs, guard)) = batch.rescan {
            self.scan(Some(dirs), guard);
        }
        let mut changed = false;
        if !batch.removed.is_empty() {
            let mut store = self.store.write();
            if self.cancelled() {
                return;
            }
            let before = (store.len(), store.dir_count());
            for path in &batch.removed {
                if !path.ancestors().skip(1).any(|p| batch.removed.contains(p)) {
                    store.remove_path(path);
                }
            }
            changed = before != (store.len(), store.dir_count());
            if changed {
                self.mark_changed();
            }
        }
        for path in batch.paths {
            if self.cancelled() {
                return;
            }
            let recursive = batch.additions.contains(&path) || batch.removed.contains(&path);
            changed |= self.reconcile(&path, recursive);
        }
        if changed {
            notify_status(&self.status_callback);
            notify_snapshot(&self.snapshot_callback);
        }
    }

    fn ancestors_allowed(&self, path: &Path, matcher: &ExclusionMatcher) -> bool {
        let key = normalize_path_for_match(path);
        if !self
            .keys
            .iter()
            .any(|root| is_same_or_descendant(&key, root))
        {
            return false;
        }
        if self.keys.contains(&key) {
            return true;
        }
        for parent in path.ancestors().skip(1) {
            let Ok(meta) = fs::symlink_metadata(parent) else {
                return false;
            };
            if !meta.is_dir() || is_symlink_or_reparse(&meta) {
                return false;
            }
            let name = parent
                .file_name()
                .unwrap_or(parent.as_os_str())
                .to_string_lossy();
            if self.keys.contains(&normalize_path_for_match(parent)) {
                return !matcher.should_exclude_root_dir(parent, &name);
            }
            let (hidden, system) = entry_attributes(&meta, &name);
            if matcher.should_exclude_child_dir(parent, &name, hidden, system) {
                return false;
            }
        }
        false
    }

    fn reconcile(&self, path: &Path, recursive: bool) -> bool {
        loop {
            if self.cancelled() {
                return false;
            }
            let matcher = self.matcher.read().clone();
            let plan = if self.ancestors_allowed(path, &matcher) {
                let known_dir = !recursive && {
                    let store = self.store.read();
                    store
                        .dir_id_by_path(&normalize_path_for_match(path))
                        .is_some_and(|id| store.dirs()[id as usize].alive)
                };
                self.prepare_sync_path(
                    path,
                    &matcher,
                    known_dir,
                    is_configured_root(path, &self.keys),
                )
            } else {
                PathSyncPlan::Remove
            };
            let mut target = self.store.write();
            if self.cancelled() {
                return false;
            }
            if !Arc::ptr_eq(&matcher, &self.matcher.read()) {
                continue;
            }
            let changed = match plan {
                PathSyncPlan::Remove => {
                    let before = (target.len(), target.dir_count());
                    target.remove_path(path);
                    before != (target.len(), target.dir_count())
                }
                PathSyncPlan::UpsertFile(entry, created) => {
                    if target
                        .dir_id_by_path(&normalize_path_for_match(path))
                        .is_some_and(|id| target.dirs()[id as usize].alive)
                    {
                        target.remove_path(path);
                    }
                    target.upsert_entry_with_created(&entry, created);
                    true
                }
                PathSyncPlan::MergeDir(scanned) => {
                    if scanned.is_empty() {
                        return false;
                    }
                    if recursive
                        || !target
                            .dir_id_by_path(&normalize_path_for_match(path))
                            .is_some_and(|id| target.dirs()[id as usize].alive)
                    {
                        // A create/rename may replace an existing file or an entire subtree.
                        target.remove_path(path);
                    }
                    merge_scanned_dirs(&mut target, scanned);
                    true
                }
                PathSyncPlan::Noop => false,
            };
            if changed {
                self.mark_changed();
            }
            return changed;
        }
    }

    fn prepare_sync_path(
        &self,
        path: &Path,
        matcher: &ExclusionMatcher,
        known_dir: bool,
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
        let modified_ts = meta.modified().map(system_time_to_unix_secs).unwrap_or(0);

        if meta.is_dir() {
            let excluded = if is_root {
                matcher.should_exclude_root_dir(path, &name)
            } else {
                matcher.should_exclude_child_dir(path, &name, is_hidden, is_system)
            };
            if excluded {
                return PathSyncPlan::Remove;
            }
            if known_dir {
                // Directory metadata changes are common on child writes. The
                // recursive watcher delivers the affected child path separately.
                return PathSyncPlan::MergeDir(vec![ScannedDir {
                    path: path.to_owned(),
                    name,
                    modified_ts,
                    is_hidden,
                    is_system,
                    files: Vec::new(),
                }]);
            }
            let explicit_root_keys = if is_root { None } else { Some(&[][..]) };
            let scanned = parallel_walk(
                &[path.to_path_buf()],
                matcher,
                &self.stop_flag,
                &self.paused,
                &self.scan_gen,
                self.generation,
                explicit_root_keys,
            );
            if self.cancelled() {
                return PathSyncPlan::Noop;
            }
            PathSyncPlan::MergeDir(scanned)
        } else if meta.is_file() {
            let ext = extract_extension(&name).to_owned();
            let size_bytes = meta.len();
            if matcher.should_exclude_leaf_file(path, &name, &ext, size_bytes, is_hidden, is_system)
            {
                return PathSyncPlan::Remove;
            }
            let parent_dir = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            PathSyncPlan::UpsertFile(
                FileEntry {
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
                },
                created_timestamp(&meta),
            )
        } else {
            PathSyncPlan::Noop
        }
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
    parallel_walk_with_options(
        roots,
        matcher,
        stop_flag,
        paused,
        scan_gen,
        expected_gen,
        explicit_root_keys,
        &HashSet::new(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn parallel_walk_with_options(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    explicit_root_keys: Option<&[String]>,
    skip: &HashSet<String>,
    failed: Option<&AtomicBool>,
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
                _ => {
                    if let Some(failed) = failed {
                        failed.store(true, Ordering::Relaxed);
                    }
                    continue;
                }
            };
            let name = root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.to_string_lossy().into_owned());
            let (is_hidden, is_system) = entry_attributes(&meta, &name);
            let excluded = if is_explicit_root(root, explicit_root_keys) {
                matcher.should_exclude_root_dir(root, &name)
            } else {
                matcher.should_exclude_child_dir(root, &name, is_hidden, is_system)
            };
            if excluded {
                continue;
            }
            let modified_ts = meta.modified().map(system_time_to_unix_secs).unwrap_or(0);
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
                    skip,
                    failed,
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
    skip: &'scope HashSet<String>,
    failed: Option<&'scope AtomicBool>,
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
            if let Some(failed) = failed {
                failed.store(true, Ordering::Relaxed);
            }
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
        let child_mtime = meta.modified().map(system_time_to_unix_secs).unwrap_or(0);

        if meta.is_dir() {
            if !skip.is_empty() && skip.contains(&normalize_root_key(&child_path)) {
                continue;
            }
            if matcher.should_exclude_child_dir(&child_path, &name, child_hidden, child_system) {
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
                created_ts: created_timestamp(&meta),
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
                skip,
                failed,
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
            store.set_last_created_ts(file.created_ts);
        }
    }
}

fn merge_scanned_dirs(store: &mut IndexStore, scanned: Vec<ScannedDir>) {
    if scanned.is_empty() {
        return;
    }

    for dir in scanned {
        let parent_id = match dir.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => store.ensure_dir_chain(parent),
            _ => crate::arena::NO_PARENT,
        };
        let dir_id = store.insert_dir(parent_id, &dir.name, dir.is_hidden, dir.is_system);
        if let Some(idx) = store.revive_file_index(parent_id, &dir.name, true) {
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
        }

        for file in dir.files {
            if let Some(idx) = store.revive_file_index(dir_id, &file.name, false) {
                store.update_file_node(
                    idx,
                    &file.ext,
                    file.category,
                    file.size_bytes,
                    file.modified_ts,
                    file.is_hidden,
                    file.is_system,
                );
                store.set_created_ts(idx, file.created_ts);
            } else {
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
                store.set_last_created_ts(file.created_ts);
            }
        }
    }
}

fn created_timestamp(meta: &Metadata) -> Option<u64> {
    meta.created()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|age| age.as_secs())
        .filter(|ts| *ts > 0)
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

pub(crate) fn is_same_or_descendant(candidate_norm: &str, ancestor_norm: &str) -> bool {
    if candidate_norm == ancestor_norm {
        return true;
    }
    candidate_norm
        .strip_prefix(ancestor_norm)
        .is_some_and(|rest| ancestor_norm.ends_with('/') || rest.starts_with('/'))
}

fn intersect_roots(dirs: &[PathBuf], roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut scoped = Vec::new();
    for dir in dirs {
        let key = normalize_path_for_match(dir);
        for root in roots {
            let root_key = normalize_path_for_match(root);
            if is_same_or_descendant(&root_key, &key) {
                scoped.push(root.clone());
            } else if is_same_or_descendant(&key, &root_key) {
                scoped.push(dir.clone());
            }
        }
    }
    dedup_roots(scoped)
}

fn is_configured_root(path: &Path, configured_root_keys: &[String]) -> bool {
    if configured_root_keys.is_empty() {
        return false;
    }
    let key = normalize_path_for_match(path);
    configured_root_keys.iter().any(|k| k == &key)
}

fn is_explicit_root(root: &Path, explicit_root_keys: Option<&[String]>) -> bool {
    match explicit_root_keys {
        None => true,
        Some(keys) => is_configured_root(root, keys),
    }
}

pub(crate) fn normalize_root_key(path: &Path) -> String {
    // A key must not change just because a directory went offline or a link
    // target changed. Never dereference roots when comparing a cached scope.
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(
                    resolved.components().next_back(),
                    Some(Component::Normal(_))
                ) =>
            {
                resolved.pop();
            }
            Component::ParentDir if resolved.has_root() => {}
            other => resolved.push(other.as_os_str()),
        }
    }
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

pub(crate) fn dedup_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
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
        if kept
            .iter()
            .any(|(_, anc, _)| is_same_or_descendant(&entry.1, anc))
        {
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

        let deduped = dedup_roots(vec![
            sub.clone(),
            work.clone(),
            sibling.clone(),
            work.clone(),
        ]);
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
    fn reconcile_removes_stale_entry_replaced_by_symlink_or_junction() {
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
        let engine = FallbackIndexEngine::new(cfg).unwrap();
        *engine.store.write() = initial;
        let worker = ScanWorker::new(&engine, 0, vec![tmp.path().to_owned()]);
        let store = &engine.store;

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

        assert!(worker.reconcile(&tracked_dir, true));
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
                assert!(worker.reconcile(&tracked_file, true));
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

    #[test]
    fn stale_worker_cannot_reinsert_after_a_root_change_or_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stale.txt");
        fs::write(&path, b"old").unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        let worker = ScanWorker::new(&engine, 0, vec![tmp.path().to_owned()]);
        assert!(worker.reconcile(&path, true));
        assert_eq!(engine.stats().file_count, 1);
        engine.set_paused(true);
        engine.start_full_scan(Vec::new());
        engine.set_paused(false);
        assert!(!worker.reconcile(&path, true));
        worker.scan(None, worker.scan_guard());
        assert_eq!(engine.stats().file_count, 0);
        assert!(engine.watcher.lock().is_none());
    }

    #[test]
    fn queued_file_notifications_reconcile_final_state_after_scan() {
        use notify::Event;
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("old.txt");
        let new = tmp.path().join("new.txt");
        fs::write(&old, b"contents").unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        let worker = ScanWorker::new(&engine, 0, vec![tmp.path().to_owned()]);
        let mut pending = PendingEvents::default();
        let event = Event::new(EventKind::Any)
            .add_path(old.clone())
            .add_path(new.clone());
        pending.push(Ok(event.clone()));
        pending.push(Ok(event));
        assert_eq!(pending.paths.len(), 2);
        worker.scan(None, worker.scan_guard());
        fs::rename(old, new).unwrap();
        worker.process(pending);
        assert_eq!(engine.stats().file_count, 1);
        let hits = engine
            .search(
                "new.txt",
                FileCategory::All,
                10,
                &HashMap::new(),
                engine.next_query_gen(),
            )
            .unwrap()
            .0;
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn targeted_scan_and_watcher_check_intermediate_directory_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("target").join("project");
        let excluded = root.join("node_modules").join("nested");
        fs::create_dir_all(&excluded).unwrap();
        let file = excluded.join("must-not-leak.txt");
        fs::write(&file, b"blocked").unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        let worker = ScanWorker::new(&engine, 0, vec![root.clone()]);
        worker.scan(Some(vec![excluded]), worker.scan_guard());
        assert!(!worker.reconcile(&file, true));
        assert_eq!(engine.stats().file_count, 0);
        let allowed = root.join("allowed.txt");
        fs::write(&allowed, b"ok").unwrap();
        assert!(worker.reconcile(&allowed, true));
        assert_eq!(
            intersect_roots(&[tmp.path().to_owned()], &worker.roots),
            vec![root]
        );
    }

    #[test]
    fn reconcile_replaces_both_file_and_directory_at_same_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("same");
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        let worker = ScanWorker::new(&engine, 0, vec![tmp.path().to_owned()]);
        fs::write(&path, b"file").unwrap();
        assert!(worker.reconcile(&path, true));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child"), b"child").unwrap();
        assert!(worker.reconcile(&path, true));
        assert_eq!(engine.stats().file_count, 1);
        fs::remove_file(path.join("child")).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::write(&path, b"new").unwrap();
        assert!(worker.reconcile(&path, true));
        assert_eq!(engine.stats().file_count, 1);
    }

    #[test]
    fn coalesced_directory_replacement_drops_old_descendants() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("same");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("old.txt"), b"old").unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        let worker = ScanWorker::new(&engine, 0, vec![tmp.path().to_owned()]);
        worker.scan(None, worker.scan_guard());
        fs::remove_file(path.join("old.txt")).unwrap();
        fs::write(path.join("new.txt"), b"new").unwrap();
        let mut batch = PendingEvents::default();
        batch.push(Ok(notify::Event::new(EventKind::Remove(
            notify::event::RemoveKind::Folder,
        ))
        .add_path(path.clone())));
        batch.push(Ok(notify::Event::new(EventKind::Create(
            notify::event::CreateKind::Folder,
        ))
        .add_path(path)));
        worker.process(batch);
        assert_eq!(engine.stats().file_count, 1);
        assert!(
            engine
                .search(
                    "old.txt",
                    FileCategory::All,
                    5,
                    &HashMap::new(),
                    engine.next_query_gen()
                )
                .unwrap()
                .0
                .is_empty()
        );
    }
}
