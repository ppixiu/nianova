//! Parallel directory fallback scanner, live `notify` watcher, and engine facade.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nianova_ext_sdk::{FileCategory, FileEntry, Result, SearchResultItem};

use nianova_platform::{VolumeDescriptor, bind_root};
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use tracing::{debug, warn};

use crate::arena::{CategoryCounts, IndexMode, IndexStats, IndexStore};
use crate::browse::{self, BrowseError, BrowsePage, BrowseRequest, SearchRevision};
use crate::exclusion::{
    ExclusionConfig, ExclusionMatcher, RuleDiff, normalize_dir_key, normalize_path_for_match,
};
use crate::mapped_store::{DeltaOverlay, MappedBaseView, MappedIndexStore, StreamingV5Builder};
use crate::ranked_page::{RankedPageCandidates, RankedPageRequest, merge_ranked_candidates};
use crate::ranking::RankingContext;
use crate::root_delta::{RootChangeOutcome, ScanRegion, plan_root_change};
use crate::search::{SearchEngine, SearchSource};
use crate::snapshot::{
    SnapshotLoadStatus, exclusion_config_hash, normalize_root_set, read_snapshot_stream,
    write_snapshot_stream,
};

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub(crate) struct ScannedFile {
    pub(crate) created_ts: Option<u64>,
    pub(crate) name: String,
    pub(crate) ext: String,
    pub(crate) category: FileCategory,
    pub(crate) size_bytes: u64,
    pub(crate) modified_ts: i64,
    pub(crate) is_hidden: bool,
    pub(crate) is_system: bool,
}

pub(crate) struct ScannedDir {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) modified_ts: i64,
    pub(crate) is_hidden: bool,
    pub(crate) is_system: bool,
    pub(crate) files: Vec<ScannedFile>,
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

/// Interactive search pool, never occupied by filesystem `read_dir` work.
pub(crate) static SEARCH_RAYON_POOL: std::sync::LazyLock<rayon::ThreadPool> =
    std::sync::LazyLock::new(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("nianova-index-search-{idx}"))
            .build()
            .expect("failed to build search rayon thread pool")
    });

/// Background scan pool; every worker thread runs at background CPU & I/O priority.
pub(crate) static SCAN_RAYON_POOL: std::sync::LazyLock<rayon::ThreadPool> =
    std::sync::LazyLock::new(|| {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("nianova-index-scan-{idx}"))
            .start_handler(|_| {
                nianova_platform::set_current_thread_background_priority(true);
            })
            .build()
            .expect("failed to build scan rayon thread pool")
    });

const STATUS_NOTIFY_INTERVAL: Duration = Duration::from_secs(1);
const WATCH_COALESCE_INTERVAL: Duration = Duration::from_millis(250);
const MMAP_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

fn monotonic_ms() -> u64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64
}

const SCAN_BATCH_MAX_DIRS: usize = 256;
const SCAN_BATCH_MAX_FILES: usize = 4096;
const SCAN_BATCH_CHANNEL_CAP: usize = 64;

/// Scans `roots` in parallel using `rayon::scope` + `std::fs::read_dir` into `store`.
///
/// Excluded directories are pruned immediately without descending into their subtrees.
/// Entries are streamed in bounded batches to avoid buffering the whole volume in memory.
pub fn sync_scan_into_store(roots: &[PathBuf], matcher: &ExclusionMatcher, store: &mut IndexStore) {
    for root in dedup_roots(roots.to_vec()) {
        store.add_explicit_root(&root);
    }
    let dummy_stop = AtomicBool::new(false);
    let dummy_paused = AtomicBool::new(false);
    let dummy_gen = AtomicU64::new(0);
    stream_walk_into(
        roots,
        matcher,
        &dummy_stop,
        &dummy_paused,
        &dummy_gen,
        0,
        None,
        &HashSet::new(),
        None,
        &[],
        |batch| {
            merge_scanned_dirs(store, batch);
            true
        },
    );
    store.shrink_to_fit();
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
    snapshot_volume_keys: Arc<RwLock<Vec<String>>>,
    search_engine: Arc<SearchEngine>,
    mmap_dir: Arc<RwLock<Option<PathBuf>>>,
    mapped: Arc<RwLock<Option<Arc<MappedIndexStore>>>>,
    delta: Arc<RwLock<DeltaOverlay>>,
    volume_descriptors: Arc<RwLock<Vec<VolumeDescriptor>>>,
    mmap_gen: Arc<AtomicU64>,
    last_query_ms: Arc<AtomicU64>,
    // Serializes root, rule and pause transitions. Worker commits use store.write().
    lifecycle: Mutex<()>,
    watcher: Mutex<Option<WatchSession>>,
    persist_lock: Mutex<()>,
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
            complete_roots: Arc::new(RwLock::new(Vec::new())),
            snapshot_volume_keys: Arc::new(RwLock::new(Vec::new())),
            search_engine: Arc::new(SearchEngine::new()),
            mmap_dir: Arc::new(RwLock::new(None)),
            mapped: Arc::new(RwLock::new(None)),
            delta: Arc::new(RwLock::new(DeltaOverlay::new())),
            volume_descriptors: Arc::new(RwLock::new(Vec::new())),
            mmap_gen: Arc::new(AtomicU64::new(0)),
            last_query_ms: Arc::new(AtomicU64::new(monotonic_ms())),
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
        let generation = self.data_gen.load(Ordering::Acquire);
        if self.mapped.read().is_some() {
            // mmap v5 persists itself in immutable generation files; clear legacy v4 blob.
            return Ok((generation, None));
        }
        let store = self.store.read();
        let roots = self.roots.read().clone();
        // A relaxed rule may allow entries absent from this generation. Never
        // publish a partial index with the new configuration's fingerprint.
        if self.pending_rescan.load(Ordering::Acquire) || roots.is_empty() || store.is_empty() {
            return Ok((generation, None));
        }
        let mut out = Vec::new();
        let wrote = write_snapshot_stream(
            &mut out,
            &store,
            self.last_updated_ts.load(Ordering::Acquire),
            &roots,
            exclusion_config_hash(&self.config.read()),
            &self.snapshot_volume_keys.read(),
        )?;
        Ok((generation, if wrote { Some(out) } else { None }))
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

    /// Streams a dirty local generation directly into `write` without building a
    /// full snapshot `Vec<u8>` or intermediate `IndexStoreSnapshot` in memory.
    ///
    /// `write` receives a producer closure (`write_fn`) returning `Ok(true)` once
    /// the whole snapshot has been written within bounds, or `Ok(false)` on size
    /// overflow (in which case the consumer should abort without committing).
    /// Empty index / pending rescan / size overflow triggers `delete_stale`.
    pub fn persist_snapshot_stream(
        &self,
        write: impl FnOnce(&mut dyn FnMut(&mut dyn Write) -> Result<bool>) -> Result<()>,
        delete_stale: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use std::cell::Cell;

        let _writer = self.persist_lock.lock();
        if !self.is_snapshot_dirty() {
            return Ok(());
        }
        let generation = self.data_gen.load(Ordering::Acquire);
        if self.mapped.read().is_some() {
            delete_stale()?;
            self.saved_gen.fetch_max(generation, Ordering::AcqRel);
            return Ok(());
        }
        let is_empty_or_partial = {
            let store = self.store.read();
            self.pending_rescan.load(Ordering::Acquire)
                || self.roots.read().is_empty()
                || store.is_empty()
        };
        if is_empty_or_partial {
            delete_stale()?;
            self.saved_gen.fetch_max(generation, Ordering::AcqRel);
            return Ok(());
        }

        let aborted = Cell::new(false);
        let completed = Cell::new(false);
        let mut write_fn = |w: &mut dyn Write| -> Result<bool> {
            let store = self.store.read();
            let roots = self.roots.read().clone();
            if self.pending_rescan.load(Ordering::Acquire) || roots.is_empty() || store.is_empty() {
                aborted.set(true);
                return Ok(false);
            }
            let wrote = write_snapshot_stream(
                w,
                &store,
                self.last_updated_ts.load(Ordering::Acquire),
                &roots,
                exclusion_config_hash(&self.config.read()),
                &self.snapshot_volume_keys.read(),
            )?;
            if wrote {
                completed.set(true);
            } else {
                aborted.set(true);
            }
            Ok(wrote)
        };

        write(&mut write_fn)?;

        if aborted.get() {
            // Oversize or became unpersistable: remove stale cache and ack this
            // generation so an un-cacheable index does not spin the writer loop.
            delete_stale()?;
            self.saved_gen.fetch_max(generation, Ordering::AcqRel);
        } else if completed.get() {
            self.saved_gen.fetch_max(generation, Ordering::AcqRel);
        }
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
        self.load_snapshot_reader(bytes, expected_roots)
    }

    /// Streams and hydrates a snapshot from `reader` without reading the whole
    /// file into a `Vec<u8>`.
    pub fn load_snapshot_reader<R: Read>(
        &self,
        reader: R,
        expected_roots: &[PathBuf],
    ) -> Result<SnapshotLoadStatus> {
        let life = self.lifecycle.lock();
        let writer = self.persist_lock.lock();
        let old_mapped;
        let (file_count, dir_count, saved_at_ts) = {
            let mut store = self.store.write();
            let status = read_snapshot_stream(
                reader,
                &mut store,
                expected_roots,
                &self.config.read(),
                &self.snapshot_volume_keys.read(),
            );
            let SnapshotLoadStatus::Loaded {
                file_count,
                dir_count,
                saved_at_ts,
            } = status
            else {
                return Ok(status);
            };
            old_mapped = self.mapped.write().take();
            self.delta.write().clear();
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
            (file_count, dir_count, saved_at_ts)
        };
        if let Some(old) = old_mapped {
            old.unmap();
        }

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
        let mmap_dir_enabled = self.mmap_dir.read().is_some();
        let mmap_active = self.mapped.read().is_some();
        if mmap_dir_enabled || mmap_active {
            let outcome = self.apply_mmap_roots_locked(delta);
            drop(life);
            notify_status(&self.status_callback);
            if outcome.changed && !outcome.pending {
                notify_snapshot(&self.snapshot_callback);
            }
            return outcome;
        }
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

    fn apply_mmap_roots_locked(&self, change: crate::root_delta::RootDelta) -> RootChangeOutcome {
        let mut store = self.store.write();
        let mmap_active = self.mapped.read().is_some();
        let roots = change.roots;
        let paused = self.paused.load(Ordering::Acquire);
        let watcher_running = self.watcher.lock().is_some();
        let stopped = self.stop_flag.load(Ordering::Acquire);
        let complete = self.complete_roots.read().clone();
        let regions = plan_root_change(&complete, &roots).scan;
        // A narrower root can be covered by an old scan while still requiring
        // a fresh base to drop siblings outside the new coverage.
        let narrowed = complete.iter().any(|old| {
            let old_key = normalize_root_key(old);
            roots.iter().any(|root| {
                let key = normalize_root_key(root);
                key != old_key && is_same_or_descendant(&key, &old_key)
            })
        });
        let compact = self.delta.read().needs_compaction;
        let rebuild =
            !roots.is_empty() && (!mmap_active || !regions.is_empty() || compact || narrowed);

        if !change.changed
            && watcher_running
            && !stopped
            && (self.active_scans.load(Ordering::Acquire) != 0 || !rebuild)
        {
            return RootChangeOutcome {
                pending: self.pending_rescan.load(Ordering::Acquire),
                ..Default::default()
            };
        }

        self.scan_gen.fetch_add(1, Ordering::AcqRel);
        self.stop_flag.store(false, Ordering::Release);
        if roots.is_empty() || !mmap_active {
            let apps = store.apps_slice().to_vec();
            *store = IndexStore::new();
            store.replace_launcher_apps(apps);
            let mut mapped = self.mapped.write();
            self.delta.write().clear();
            if let Some(old) = mapped.take() {
                old.unmap();
            }
        } else if change.changed {
            let mut overlay = self.delta.write();
            overlay.overlay_store.retain_roots(&roots);
            overlay.overlay_store.prune(&self.matcher.read());
            for old in &complete {
                let old_key = normalize_root_key(old);
                if !roots.iter().any(|root| {
                    let key = normalize_root_key(root);
                    is_same_or_descendant(&old_key, &key) || is_same_or_descendant(&key, &old_key)
                }) {
                    overlay.shadow_base_path(old);
                }
            }
            overlay.needs_compaction |= narrowed;
            overlay.record_changes(0);
        }
        *self.roots.write() = roots.clone();
        *self.complete_roots.write() = if mmap_active {
            intersect_roots(&complete, &roots)
        } else {
            Vec::new()
        };
        self.pending_rescan.store(rebuild, Ordering::Release);
        if change.changed || rebuild {
            self.data_gen.fetch_add(1, Ordering::AcqRel);
            self.last_updated_ts.store(
                if roots.is_empty() { 0 } else { now_unix_ts() },
                Ordering::Release,
            );
            self.next_query_gen();
        }
        drop(store);
        let scheduled_regions = if rebuild && !paused { roots.len() } else { 0 };
        if roots.is_empty() || paused {
            self.watcher.lock().take();
        } else {
            let regions = (!rebuild).then(Vec::new);
            self.start_worker(roots, regions);
        }
        RootChangeOutcome {
            changed: change.changed,
            scheduled_regions,
            pending: rebuild,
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
        let (session, events) =
            WatchSession::new(&worker.roots, worker.keys.clone(), worker.matcher.clone());
        let queue = session.queue.clone();
        let previous = self.watcher.lock().replace(session);
        let queued = previous.map(|previous| {
            let WatchSession {
                _watcher, queue, ..
            } = previous;
            drop(_watcher);
            std::mem::take(&mut *queue.lock())
        });
        let listen_only = regions.as_ref().is_some_and(Vec::is_empty) && worker.mmap_base_active();
        let guard = (!listen_only).then(|| worker.scan_guard());
        if let Err(err) = std::thread::Builder::new()
            .name("nianova-index-scan".into())
            .spawn(move || {
                let mut status_pending = false;
                if let Some(guard) = guard {
                    match regions {
                        Some(regions) => worker.scan_regions(regions, &queue, queued, guard),
                        None => {
                            worker.scan(None, guard);
                            if let Some(previous) = queued {
                                status_pending = worker.process(previous);
                            }
                        }
                    }
                } else {
                    if let Some(previous) = queued {
                        status_pending = worker.process(previous);
                    }
                    status_pending |= worker.refresh_prefix_counts();
                }
                let mut last_status_notify = Instant::now();
                let mut idle_check = Instant::now() + MMAP_IDLE_TIMEOUT;
                while !worker.cancelled() {
                    let now = Instant::now();
                    if status_pending
                        && now.duration_since(last_status_notify) >= STATUS_NOTIFY_INTERVAL
                    {
                        notify_status(&worker.status_callback);
                        last_status_notify = Instant::now();
                        status_pending = false;
                    }
                    if now >= idle_check {
                        status_pending |= worker.refresh_prefix_counts();
                        worker.unmap_if_idle();
                        idle_check = Instant::now() + MMAP_IDLE_TIMEOUT;
                    }
                    let deadline = if status_pending {
                        idle_check.min(last_status_notify + STATUS_NOTIFY_INTERVAL)
                    } else {
                        idle_check
                    };
                    match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(()) if !worker.cancelled() => {
                            let deadline = Instant::now() + WATCH_COALESCE_INTERVAL;
                            while !worker.cancelled() {
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero() || events.recv_timeout(remaining).is_err() {
                                    break;
                                }
                            }
                            if worker.cancelled() {
                                break;
                            }
                            let batch = std::mem::take(&mut *queue.lock());
                            status_pending |= worker.process(batch);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
                if status_pending {
                    notify_status(&worker.status_callback);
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
            let mmap_base = self.mapped.read().clone();
            if let Some(mapped) = mmap_base {
                let mut delta = self.delta.write();
                let overlay_removed = delta.overlay_store.prune_no_compact(&matcher);
                delta.overlay_store.shrink_to_fit();
                diff.newly_excluded_count += overlay_removed;
                if diff.has_additions {
                    let base_removed =
                        prune_mapped_base_with_matcher(&mapped, &matcher, &mut delta);
                    diff.newly_excluded_count += base_removed;
                }
                delta.record_changes(overlay_removed + 1);
            } else if diff.has_additions {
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
        let next_hash = exclusion_config_hash(&next);
        let _life = self.lifecycle.lock();
        let mut store = self.store.write();
        *self.config.write() = next;
        *self.matcher.write() = matcher;
        let base = self.mapped.read().clone();
        if let Some(mapped) = base
            && mapped.exclusion_hash != next_hash
        {
            let old = self.mapped.write().take();
            self.delta.write().clear();
            let apps = store.apps_slice().to_vec();
            *store = IndexStore::new();
            store.replace_launcher_apps(apps);
            drop(store);
            if let Some(old) = old {
                old.unmap();
            }
        }
        Ok(())
    }

    pub(crate) fn search_engine(&self) -> &SearchEngine {
        self.search_engine.as_ref()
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
        self.set_launcher_apps(apps.into_iter().map(crate::LauncherApp::from).collect());
    }

    pub fn set_launcher_apps(&self, apps: Vec<crate::LauncherApp>) {
        self.store.write().replace_launcher_apps(apps.clone());
        {
            let mut delta = self.delta.write();
            delta.overlay_store.replace_launcher_apps(apps);
            delta.record_changes(0);
        }
        notify_status(&self.status_callback);
    }

    /// Returns a snapshot of current index mode, counts, and flags.
    pub fn stats(&self) -> IndexStats {
        let is_paused = self.paused.load(Ordering::Acquire);
        let is_scanning = self.active_scans.load(Ordering::Acquire) > 0;
        let mode = if is_paused {
            IndexMode::Paused
        } else {
            IndexMode::FallbackDirIndex
        };
        if let Some(mapped) = self.mapped.read().as_ref() {
            let delta = self.delta.read();
            let hidden_files = delta
                .tombstone_count
                .saturating_add(delta.removed_exact_paths.len())
                .saturating_add(delta.masked_base_files);
            let file_count = mapped
                .file_count
                .saturating_sub(hidden_files)
                .saturating_add(delta.overlay_store.file_count());
            let dir_count = mapped
                .dir_count
                .saturating_sub(delta.masked_base_dirs)
                .saturating_add(delta.overlay_store.dir_count());
            return IndexStats {
                mode,
                file_count,
                dir_count,
                last_updated_ts: self.last_updated_ts.load(Ordering::Relaxed),
                is_paused,
                is_scanning,
                app_count: delta.overlay_store.apps_slice().len(),
                offline_roots: 0,
            };
        }
        let store = self.store.read();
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
        if self.mapped.read().is_some() {
            return self
                .search_mmap_with_scores(query, category, limit, mru_boost, cancel, my_gen)
                .map(|(rows, counts)| (rows.into_iter().map(|(item, _)| item).collect(), counts));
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
        if self.mapped.read().is_some() {
            return self.search_mmap_with_scores(
                query,
                category,
                limit,
                mru_boost,
                &self.query_gen,
                my_gen,
            );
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

    fn search_mmap_with_scores(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        cancel: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        self.with_mmap_sources(cancel, my_gen, |base, overlay, se| {
            let base_res = match base {
                Some(b) => se.search_with_scores_source(
                    b, query, category, limit, mru_boost, cancel, my_gen,
                )?,
                None => (Vec::new(), CategoryCounts::default()),
            };
            let over_res =
                se.search_with_scores(overlay, query, category, limit, mru_boost, cancel, my_gen)?;
            Some(merge_scored_results(
                base_res.0, over_res.0, base_res.1, over_res.1, limit,
            ))
        })
    }

    /// Ranked search over either the pure in-memory store or the mmap base + delta overlay.
    #[allow(clippy::too_many_arguments)]
    pub fn search_ranked_with_scores(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        context: &RankingContext,
        catalog_paths: &HashSet<String>,
        cancel_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<(Vec<(SearchResultItem, i64)>, CategoryCounts)> {
        if cancel_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        if self.mapped.read().is_some() {
            return self.with_mmap_sources(cancel_gen, my_gen, |base, overlay, se| {
                let base_res = match base {
                    Some(b) => se.search_ranked_with_scores_source(
                        b,
                        query,
                        category,
                        limit,
                        context,
                        catalog_paths,
                        cancel_gen,
                        my_gen,
                    )?,
                    None => (Vec::new(), CategoryCounts::default()),
                };
                let over_res = se.search_ranked_with_scores(
                    overlay,
                    query,
                    category,
                    limit,
                    context,
                    catalog_paths,
                    cancel_gen,
                    my_gen,
                )?;
                Some(merge_scored_results(
                    base_res.0, over_res.0, base_res.1, over_res.1, limit,
                ))
            });
        }
        let store = self.store.read();
        self.search_engine.search_ranked_with_scores(
            &store,
            query,
            category,
            limit,
            context,
            catalog_paths,
            cancel_gen,
            my_gen,
        )
    }

    /// Bounded ranked page (non-empty or empty query) over mmap base + overlay or `store`.
    pub fn search_ranked_page(
        &self,
        request: &RankedPageRequest,
        cancel_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<RankedPageCandidates> {
        if cancel_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        if self.mapped.read().is_some() {
            return self.with_mmap_sources(cancel_gen, my_gen, |base, overlay, se| {
                let base_page = match base {
                    Some(b) => se.search_ranked_page_in_source(
                        b,
                        request,
                        &HashSet::new(),
                        cancel_gen,
                        my_gen,
                    )?,
                    None => RankedPageCandidates {
                        items: Vec::new(),
                        counts: CategoryCounts::default(),
                        has_more: false,
                    },
                };
                let over_page = se.search_ranked_page_in_store(
                    overlay,
                    request,
                    &HashSet::new(),
                    cancel_gen,
                    my_gen,
                )?;
                Some(merge_ranked_candidates(
                    vec![base_page, over_page],
                    request.page_size,
                ))
            });
        }
        let store = self.store.read();
        self.search_engine.search_ranked_page_in_store(
            &store,
            request,
            &HashSet::new(),
            cancel_gen,
            my_gen,
        )
    }

    /// Quick-start empty-query recommendations over mmap base + overlay or `store`.
    pub fn quick_recommendations(
        &self,
        category: FileCategory,
        context: &RankingContext,
        cancel_gen: &AtomicU64,
        my_gen: u64,
    ) -> Option<Vec<SearchResultItem>> {
        if cancel_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        let stop = || cancel_gen.load(Ordering::Relaxed) != my_gen;
        if self.mapped.read().is_some() {
            return self.with_mmap_sources(cancel_gen, my_gen, |base, overlay, _se| {
                let mut rows = browse::recommendation_sources(
                    &[overlay as &dyn SearchSource],
                    category,
                    context,
                    &HashSet::new(),
                    &stop,
                )?;
                if let Some(b) = base {
                    let base_rows = browse::recommendation_sources(
                        &[b as &dyn SearchSource],
                        category,
                        context,
                        &HashSet::new(),
                        &stop,
                    )?;
                    rows.extend(base_rows);
                }
                if stop() {
                    return None;
                }
                Some(browse::select_recommendations(rows))
            });
        }
        let store = self.store.read();
        browse::recommendation_candidates(&[&store], category, context, &HashSet::new(), &stop)
            .map(browse::select_recommendations)
    }

    /// Category browse page with keyset cursor over mmap base + overlay or `store`.
    pub fn browse_page(
        &self,
        request: &BrowseRequest,
        revision: SearchRevision,
        cancel_gen: &AtomicU64,
        my_gen: u64,
    ) -> std::result::Result<BrowsePage, BrowseError> {
        if cancel_gen.load(Ordering::Relaxed) != my_gen {
            return Err(BrowseError::Cancelled);
        }
        let stop = || cancel_gen.load(Ordering::Relaxed) != my_gen;
        if self.mapped.read().is_some() {
            return self
                .with_mmap_sources(cancel_gen, my_gen, |base, overlay, _se| {
                    if stop() {
                        return None;
                    }
                    let res = match base {
                        Some(b) => browse::browse_sources(
                            &[b as &dyn SearchSource, overlay as &dyn SearchSource],
                            request,
                            revision,
                            &stop,
                        ),
                        None => browse::browse_sources(
                            &[overlay as &dyn SearchSource],
                            request,
                            revision,
                            &stop,
                        ),
                    };
                    Some(res)
                })
                .unwrap_or(Err(BrowseError::Cancelled));
        }
        let store = self.store.read();
        browse::browse_stores(&[&store], request, revision, &stop)
    }

    /// Configures the directory holding low-memory v5 mmap generation files.
    ///
    /// Also attempts an immediate load of the newest valid, config-matching
    /// `index-*.v5` so fallback startup can serve results without an initial full scan.
    pub fn set_mmap_dir(&self, dir: PathBuf) {
        self.set_mmap_dir_with_roots(dir, &[]);
    }

    pub fn set_mmap_dir_with_roots(&self, dir: PathBuf, expected_roots: &[PathBuf]) {
        if fs::create_dir_all(&dir).is_err() {
            warn!(dir = %dir.display(), "failed to create mmap index directory");
            *self.mmap_dir.write() = None;
            return;
        }
        *self.mmap_dir.write() = Some(dir.clone());
        if self.volume_descriptors.read().is_empty()
            && let Ok(vols) =
                <nianova_platform::PlatformVolumes as nianova_platform::VolumeBackend>::volumes(
                    &nianova_platform::PlatformVolumes,
                )
        {
            *self.volume_descriptors.write() = vols;
        }
        let life = self.lifecycle.lock();
        let _ = self.hydrate_mmap_from_disk(&dir, expected_roots);
        drop(life);
        notify_status(&self.status_callback);
    }

    /// Returns the configured mmap directory, if any.
    pub fn mmap_dir(&self) -> Option<PathBuf> {
        self.mmap_dir.read().clone()
    }

    /// Returns `true` when queries are currently served from `MappedIndexStore`.
    pub fn is_mmap_active(&self) -> bool {
        self.mapped.read().is_some()
    }

    /// Returns `true` when the delta overlay exceeds the compaction threshold.
    pub fn needs_mmap_compaction(&self) -> bool {
        self.delta.read().needs_compaction
    }

    /// Updates volume medium descriptors used to throttle HDD / removable scans.
    pub fn set_volume_descriptors(&self, volumes: &[VolumeDescriptor]) {
        *self.volume_descriptors.write() = volumes.to_vec();
    }

    /// Releases idle memory: unmaps the base mmap file (if active) or drops/shrinks
    /// the in-memory `FileLookup`, clears refinement cache, and trims working set.
    pub fn release_idle_memory(&self) {
        let base = self.mapped.read().clone();
        if let Some(mapped) = base {
            mapped.unmap();
            self.store.write().shrink_to_fit();
            self.delta.write().overlay_store.shrink_to_fit();
        } else {
            let mut store = self.store.write();
            store.drop_file_lookup();
            store.shrink_to_fit();
        }
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
    }

    fn with_mmap_sources<T>(
        &self,
        cancel: &AtomicU64,
        my_gen: u64,
        f: impl FnOnce(Option<&MappedBaseView<'_>>, &IndexStore, &SearchEngine) -> Option<T>,
    ) -> Option<T> {
        if cancel.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        self.last_query_ms.store(monotonic_ms(), Ordering::Release);
        let base = self.mapped.read();
        let mapped = base.as_ref()?.clone();
        let delta = self.delta.read();
        drop(base);
        let mapping_opt = mapped.ensure_mapped().ok();
        let view = mapping_opt
            .as_ref()
            .and_then(|m| MappedBaseView::new(&mapped, m, &delta).ok());
        let overlay: &IndexStore = &delta.overlay_store;
        f(view.as_ref(), overlay, self.search_engine.as_ref())
    }

    /// Caller must hold `self.lifecycle`. Installs `store` into `mapped` and resets delta/store files.
    fn install_mapped_store_locked(
        &self,
        new_store: MappedIndexStore,
        configured_roots: &[PathBuf],
        saved_at_ts: i64,
    ) -> (Arc<MappedIndexStore>, Option<Arc<MappedIndexStore>>) {
        let new_arc = Arc::new(new_store);
        let install_roots = if configured_roots.is_empty() {
            new_arc.roots.clone()
        } else {
            dedup_roots(configured_roots.to_vec())
        };
        let old = {
            let mut store_guard = self.store.write();
            let mut mapped = self.mapped.write();
            let apps = store_guard.apps_slice().to_vec();
            let mut clean_store = IndexStore::new();
            clean_store.replace_launcher_apps(apps.clone());
            *store_guard = clean_store;

            let mut delta_guard = self.delta.write();
            let mut new_delta = DeltaOverlay::new();
            new_delta.overlay_store.replace_launcher_apps(apps);
            *delta_guard = new_delta;
            mapped.replace(Arc::clone(&new_arc))
        };
        *self.roots.write() = install_roots.clone();
        *self.complete_roots.write() = install_roots;
        self.pending_rescan.store(false, Ordering::Release);
        self.last_updated_ts.store(saved_at_ts, Ordering::Release);
        self.data_gen.fetch_add(1, Ordering::AcqRel);
        self.search_engine.clear_refinement_cache();
        (new_arc, old)
    }

    fn hydrate_mmap_from_disk(&self, dir: &Path, expected_roots: &[PathBuf]) -> bool {
        let excl_hash = exclusion_config_hash(&self.config.read());
        let cur_roots = if expected_roots.is_empty() {
            self.roots.read().clone()
        } else {
            dedup_roots(expected_roots.to_vec())
        };
        let vol_keys = self.snapshot_volume_keys.read().clone();
        match MappedIndexStore::open_latest_matching(dir, excl_hash, &cur_roots, &vol_keys) {
            Ok(Some(store)) => {
                let ts = store.saved_at_ts;
                let (new_arc, old) = self.install_mapped_store_locked(store, &cur_roots, ts);
                if let Some(old) = old {
                    old.unmap();
                }
                new_arc.cleanup_other_generations();
                true
            }
            Ok(None) | Err(_) => false,
        }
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
        let life = self.lifecycle.lock();
        self.stop_locked();
        let old_mapped = self.mapped.write().take();
        {
            let mut store = self.store.write();
            let apps = store.apps_slice().to_vec();
            *store = IndexStore::new();
            store.replace_launcher_apps(apps);
            self.delta.write().clear();
        }
        if let Some(old) = old_mapped {
            old.unmap();
        }
        self.roots.write().clear();
        self.complete_roots.write().clear();
        self.pending_rescan.store(false, Ordering::Release);
        let generation = self.data_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.saved_gen.store(generation, Ordering::Release);
        self.last_updated_ts.store(0, Ordering::Release);
        // Rehydrate cached v5 mmap so a later disconnect can serve results immediately.
        if let Some(dir) = self.mmap_dir.read().clone() {
            let _ = self.hydrate_mmap_from_disk(&dir, &[]);
        }
        drop(life);
    }
}

fn merge_scored_results(
    base: Vec<(SearchResultItem, i64)>,
    overlay: Vec<(SearchResultItem, i64)>,
    mut base_counts: CategoryCounts,
    over_counts: CategoryCounts,
    limit: usize,
) -> (Vec<(SearchResultItem, i64)>, CategoryCounts) {
    base_counts.merge(over_counts);
    let mut merged: Vec<(SearchResultItem, i64)> = Vec::with_capacity(base.len() + overlay.len());
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (item, score) in base.into_iter().chain(overlay) {
        let key = crate::ranked_page::result_key(&item);
        if let Some(&pos) = positions.get(&key) {
            if score >= merged[pos].1 {
                merged[pos] = (item, score);
            }
            continue;
        }
        positions.insert(key, merged.len());
        merged.push((item, score));
    }
    merged.sort_by_cached_key(|(item, score)| {
        (Reverse(*score), crate::ranked_page::result_key(item))
    });
    merged.truncate(limit);
    (merged, base_counts)
}

fn next_mmap_generation(counter: &AtomicU64, dir: &Path) -> u64 {
    let disk_max = MappedIndexStore::list_generation_files(dir)
        .ok()
        .and_then(|v| v.first().map(|(g, _)| *g))
        .unwrap_or(0);
    loop {
        let cur = counter.load(Ordering::Acquire);
        let next = (cur.saturating_add(1)).max(disk_max.saturating_add(1));
        if counter
            .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return next;
        }
    }
}

fn prune_mapped_base_with_matcher(
    mapped: &MappedIndexStore,
    matcher: &ExclusionMatcher,
    delta: &mut DeltaOverlay,
) -> usize {
    let was_mapped = mapped.is_mapped();
    let mapping = match mapped.ensure_mapped() {
        Ok(m) => m,
        Err(_) => return 0,
    };
    let empty_delta = DeltaOverlay::new();
    let mut killed: Vec<u32> = Vec::new();
    {
        let Ok(view) = MappedBaseView::new(mapped, &mapping, &empty_delta) else {
            return 0;
        };
        for idx in 0..mapped.file_slots_count() {
            if delta.is_tombstoned(idx) {
                continue;
            }
            let Some(node) = view.file_node(idx) else {
                continue;
            };
            if !node.is_alive() {
                continue;
            }
            let entry = view.materialize_entry(idx);
            if matcher.should_exclude_entry(&entry)
                && let Ok(u_idx) = u32::try_from(idx)
            {
                killed.push(u_idx);
            }
        }
    }
    drop(mapping);
    if !was_mapped {
        mapped.unmap();
    }
    let mut newly = 0usize;
    for u_idx in killed {
        if delta.tombstone_index(u_idx as usize) {
            newly += 1;
        }
    }
    if newly > 0 {
        delta.record_changes(newly);
    }
    newly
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
    removed_files: HashSet<PathBuf>,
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
                    EventKind::Remove(kind) => {
                        self.removed.extend(e.paths.iter().cloned());
                        if kind == RemoveKind::File {
                            self.removed_files.extend(e.paths.iter().cloned());
                        } else {
                            for path in &e.paths {
                                self.removed_files.remove(path);
                            }
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                        self.removed.extend(e.paths.iter().cloned());
                        for path in &e.paths {
                            self.removed_files.remove(path);
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                        self.removed_files.remove(&e.paths[0]);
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
        self.removed_files.clear();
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
    fn new(
        roots: &[PathBuf],
        root_keys: Vec<String>,
        matcher: Arc<RwLock<Arc<ExclusionMatcher>>>,
    ) -> (Self, mpsc::Receiver<()>) {
        let (wake, events) = mpsc::sync_channel(1);
        let queue = Arc::new(Mutex::new(PendingEvents::default()));
        let wake_worker = wake.clone();
        let pending = queue.clone();
        let watcher =
            match notify::recommended_watcher(move |mut event: notify::Result<notify::Event>| {
                if let Ok(event) = &mut event {
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    if !event.need_rescan() && !event.paths.is_empty() {
                        let matcher = matcher.read().clone();
                        if !retain_watched_paths(event, &matcher, &root_keys) {
                            return;
                        }
                    }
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

fn retain_watched_paths(
    event: &mut notify::Event,
    matcher: &ExclusionMatcher,
    root_keys: &[String],
) -> bool {
    let is_dir = match event.kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => Some(true),
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(ModifyKind::Data(_)) => Some(false),
        _ => None,
    };
    let retain = |path: &PathBuf| !matcher.should_exclude_path_fast(path, is_dir, root_keys);
    if matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
    ) {
        let keep_from = retain(&event.paths[0]);
        let mut from = true;
        event.paths.retain(|path| {
            if std::mem::take(&mut from) {
                keep_from
            } else {
                retain(path)
            }
        });
        // Keep the surviving path's original role when the other side is excluded.
        if !keep_from {
            event.kind = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        } else if event.paths.len() == 1 {
            event.kind = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        }
    } else {
        event.paths.retain(retain);
    }
    !event.paths.is_empty()
}

/// A single ordered consumer per root generation. Watcher callbacks only enqueue
/// paths, including while the initial traversal or a targeted rescan is running.
struct ScanWorker {
    roots: Vec<PathBuf>,
    complete_roots: Arc<RwLock<Vec<PathBuf>>>,
    keys: Vec<String>,
    generation: u64,
    store: Arc<RwLock<IndexStore>>,
    config: Arc<RwLock<ExclusionConfig>>,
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
    mmap_dir: Arc<RwLock<Option<PathBuf>>>,
    mapped: Arc<RwLock<Option<Arc<MappedIndexStore>>>>,
    delta: Arc<RwLock<DeltaOverlay>>,
    volume_descriptors: Arc<RwLock<Vec<VolumeDescriptor>>>,
    last_query_ms: Arc<AtomicU64>,
    mmap_gen: Arc<AtomicU64>,
    snapshot_volume_keys: Arc<RwLock<Vec<String>>>,
    search_engine: Arc<SearchEngine>,
}

impl ScanWorker {
    fn new(engine: &FallbackIndexEngine, generation: u64, roots: Vec<PathBuf>) -> Self {
        Self {
            keys: roots.iter().map(|p| normalize_path_for_match(p)).collect(),
            roots,
            complete_roots: engine.complete_roots.clone(),
            generation,
            store: engine.store.clone(),
            config: engine.config.clone(),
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
            mmap_dir: engine.mmap_dir.clone(),
            mapped: engine.mapped.clone(),
            delta: engine.delta.clone(),
            volume_descriptors: engine.volume_descriptors.clone(),
            mmap_gen: engine.mmap_gen.clone(),
            last_query_ms: engine.last_query_ms.clone(),
            snapshot_volume_keys: engine.snapshot_volume_keys.clone(),
            search_engine: engine.search_engine.clone(),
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

    fn mmap_enabled(&self) -> bool {
        self.mmap_dir.read().is_some()
    }

    fn mmap_base_active(&self) -> bool {
        self.mapped.read().is_some()
    }

    fn unmap_if_idle(&self) {
        if self.active_scans.load(Ordering::Acquire) != 0 {
            return;
        }
        if monotonic_ms().saturating_sub(self.last_query_ms.load(Ordering::Acquire))
            >= MMAP_IDLE_TIMEOUT.as_millis() as u64
            && let Some(mapped) = self.mapped.read().as_ref()
        {
            mapped.unmap();
        }
    }

    fn refresh_prefix_counts(&self) -> bool {
        let Some(mapped) = self.mapped.read().clone() else {
            return false;
        };
        let Some(mapping) = mapped.current_mapping() else {
            return false;
        };
        let (revision, masks) = {
            let delta = self.delta.read();
            if delta.removed_dir_prefixes.is_empty() || !delta.prefix_counts_dirty {
                return false;
            }
            let mut masks = DeltaOverlay::new();
            masks
                .removed_dir_prefixes
                .clone_from(&delta.removed_dir_prefixes);
            masks.tombstones.clone_from(&delta.tombstones);
            (delta.revision, masks)
        };
        let Ok(view) = MappedBaseView::new_uncached(&mapped, &mapping, &masks) else {
            return false;
        };
        let (files, dirs) = view.prefix_masked_counts();
        let base = self.mapped.read();
        if self.cancelled()
            || !base
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &mapped))
        {
            return false;
        }
        let mut delta = self.delta.write();
        if delta.revision == revision {
            delta.masked_base_files = files;
            delta.masked_base_dirs = dirs;
            delta.prefix_counts_dirty = false;
            return true;
        }
        false
    }

    fn scan_regions(
        &self,
        regions: Vec<ScanRegion>,
        queue: &Mutex<PendingEvents>,
        previous: Option<PendingEvents>,
        mut guard: ScanGuard,
    ) {
        let mmap_overlay = self.mmap_base_active();
        let mut complete = true;
        let matcher = self.matcher.read().clone();
        let volumes = self.volume_descriptors.read().clone();
        let mut merged_any = false;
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
            stream_walk_into(
                std::slice::from_ref(&region.root),
                &matcher,
                &self.stop_flag,
                &self.paused,
                &self.scan_gen,
                self.generation,
                Some(&self.keys),
                &skip,
                Some(&failed),
                &volumes,
                |batch| {
                    if self.cancelled() {
                        return false;
                    }
                    if mmap_overlay {
                        let paths: Vec<PathBuf> = batch.iter().map(|d| d.path.clone()).collect();
                        let count = batch.len();
                        let _target = self.store.write();
                        if self.cancelled() {
                            return false;
                        }
                        let mut delta = self.delta.write();
                        for p in &paths {
                            delta.shadow_base_path(p);
                        }
                        merge_scanned_dirs(&mut delta.overlay_store, batch);
                        delta.record_changes(count);
                        merged_any = true;
                        return true;
                    }
                    let mut store = self.store.write();
                    if self.cancelled() {
                        return false;
                    }
                    merge_scanned_dirs(&mut store, batch);
                    merged_any = true;
                    true
                },
            );
            complete &= !failed.load(Ordering::Relaxed);
            if self.cancelled() {
                return;
            }
            if merged_any {
                let mut store = self.store.write();
                if self.cancelled() {
                    return;
                }
                let current = self.matcher.read().clone();
                if mmap_overlay {
                    let mut delta = self.delta.write();
                    if !Arc::ptr_eq(&matcher, &current) {
                        delta.overlay_store.prune_no_compact(&current);
                    }
                    delta.overlay_store.shrink_to_fit();
                } else if !Arc::ptr_eq(&matcher, &current) {
                    store.prune(&current);
                }
                self.mark_changed();
                merged_any = false;
            }
        }
        if let Some(previous) = previous {
            self.process(previous);
        }
        let queued = std::mem::take(&mut *queue.lock());
        self.process(queued);
        {
            let mut store = self.store.write();
            if self.cancelled() {
                return;
            }
            if mmap_overlay {
                let mut delta = self.delta.write();
                delta.overlay_store.maybe_compact();
                delta.overlay_store.shrink_to_fit();
            } else {
                store.maybe_compact();
                store.shrink_to_fit();
            }
            if complete {
                *self.complete_roots.write() = self.roots.clone();
            }
            self.pending_rescan.store(!complete, Ordering::Release);
        }
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
        guard.merged = true;
        if complete {
            notify_snapshot(&self.snapshot_callback);
        }
    }

    fn scan(&self, scoped: Option<Vec<PathBuf>>, mut guard: ScanGuard) {
        if self.cancelled() {
            return;
        }
        if scoped.is_none() && self.mmap_enabled() && !self.roots.is_empty() {
            while self.scan_mmap_full() {
                if self.cancelled() || !self.pending_rescan.load(Ordering::Acquire) {
                    guard.merged = true;
                    return;
                }
                // The matcher changed during traversal. Retry with the current rules.
            }
            if self.cancelled() || self.mmap_base_active() {
                return;
            }
            // Streaming builder failed (e.g. disk full): fall back to in-memory scan.
            warn!("mmap v5 scan did not commit; falling back to in-memory scan for this pass");
        }
        let matcher = self.matcher.read().clone();
        if scoped.is_some() && self.mmap_base_active() {
            self.scan_scoped_overlay(scoped.unwrap_or_default(), guard, &matcher);
            return;
        }
        let volumes = self.volume_descriptors.read().clone();
        let scoped = scoped.map(|mut dirs| {
            dirs.retain(|p| self.ancestors_allowed(p, &matcher));
            dirs
        });
        let was_full_scan = scoped.is_none();
        let mut target = if let Some(dirs) = scoped {
            stream_walk_into(
                &dirs,
                &matcher,
                &self.stop_flag,
                &self.paused,
                &self.scan_gen,
                self.generation,
                Some(&self.keys),
                &HashSet::new(),
                None,
                &volumes,
                |batch| {
                    if self.cancelled() {
                        return false;
                    }
                    let mut target = self.store.write();
                    if self.cancelled() {
                        return false;
                    }
                    merge_scanned_dirs(&mut target, batch);
                    true
                },
            );
            if self.cancelled() {
                return;
            }
            let mut target = self.store.write();
            if self.cancelled() {
                return;
            }
            target.maybe_compact();
            target
        } else {
            let mut fresh = IndexStore::new();
            fresh.set_explicit_roots(&self.roots);
            stream_walk_into(
                &self.roots,
                &matcher,
                &self.stop_flag,
                &self.paused,
                &self.scan_gen,
                self.generation,
                Some(&self.keys),
                &HashSet::new(),
                None,
                &volumes,
                |batch| {
                    if self.cancelled() {
                        return false;
                    }
                    merge_scanned_dirs(&mut fresh, batch);
                    true
                },
            );
            if self.cancelled() {
                return;
            }
            fresh.shrink_to_fit();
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
        if was_full_scan {
            let old_mapped = self.mapped.write().take();
            if let Some(old) = old_mapped {
                self.delta.write().clear();
                old.unmap();
            }
        }
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
        guard.merged = true;
        notify_snapshot(&self.snapshot_callback);
    }

    /// Offline streaming v5 build into `mmap_dir`, then one atomic swap into `mapped`.
    /// Returns `true` when a generation was committed or a rescan was superseded/cancelled.
    fn scan_mmap_full(&self) -> bool {
        let Some(mmap_dir) = self.mmap_dir.read().clone() else {
            return false;
        };
        let matcher = self.matcher.read().clone();
        let excl_hash = exclusion_config_hash(&self.config.read());
        let gen_num = next_mmap_generation(&self.mmap_gen, &mmap_dir);
        let saved_at = now_unix_ts();
        let mut builder = match StreamingV5Builder::new(&mmap_dir, gen_num, saved_at, excl_hash) {
            Ok(b) => b,
            Err(err) => {
                warn!(error = %err, "failed to create v5 streaming builder");
                return false;
            }
        };
        let volume_keys = self.snapshot_volume_keys.read().clone();
        let explicit_root_keys: Vec<String> = self
            .roots
            .iter()
            .map(|p| normalize_path_for_match(p))
            .collect();
        builder.set_metadata(&self.roots, &volume_keys, &explicit_root_keys);

        let volumes = self.volume_descriptors.read().clone();
        let io_failed = AtomicBool::new(false);
        stream_walk_into(
            &self.roots,
            &matcher,
            &self.stop_flag,
            &self.paused,
            &self.scan_gen,
            self.generation,
            Some(&self.keys),
            &HashSet::new(),
            None,
            &volumes,
            |batch| {
                if self.cancelled() || io_failed.load(Ordering::Relaxed) {
                    return false;
                }
                if builder.push_scanned_dirs(&batch).is_err() {
                    io_failed.store(true, Ordering::Relaxed);
                    return false;
                }
                true
            },
        );
        if self.cancelled() {
            // Cancelled: drop builder (cleans .part staging); old base remains active.
            return true;
        }
        if io_failed.load(Ordering::Relaxed) {
            return false;
        }
        let new_store = match builder.finish() {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to finalize v5 mmap generation");
                return false;
            }
        };
        // Atomically switch base mapping, reset DeltaOverlay, and clear in-memory file arena.
        let (new_arc, old_mapped) = {
            let mut target_store = self.store.write();
            if self.cancelled() {
                return true;
            }
            if !Arc::ptr_eq(&matcher, &self.matcher.read()) {
                self.pending_rescan.store(true, Ordering::Release);
                return true;
            }
            let new_arc = Arc::new(new_store);
            let mut mapped = self.mapped.write();
            {
                let apps = target_store.apps_slice().to_vec();
                let mut clean = IndexStore::new();
                clean.replace_launcher_apps(apps.clone());
                *target_store = clean;

                let mut delta_guard = self.delta.write();
                let mut fresh_delta = DeltaOverlay::new();
                fresh_delta.overlay_store.replace_launcher_apps(apps);
                *delta_guard = fresh_delta;
            }
            let old_mapped = mapped.replace(Arc::clone(&new_arc));
            *self.complete_roots.write() = self.roots.clone();
            self.pending_rescan.store(false, Ordering::Release);
            self.mark_changed();
            (new_arc, old_mapped)
        };
        if let Some(old) = old_mapped {
            old.unmap();
        }
        new_arc.cleanup_other_generations();
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
        notify_snapshot(&self.snapshot_callback);
        true
    }

    fn scan_scoped_overlay(
        &self,
        dirs: Vec<PathBuf>,
        mut guard: ScanGuard,
        matcher: &Arc<ExclusionMatcher>,
    ) {
        let dirs: Vec<PathBuf> = dirs
            .into_iter()
            .filter(|p| self.ancestors_allowed(p, matcher))
            .collect();
        let volumes = self.volume_descriptors.read().clone();
        stream_walk_into(
            &dirs,
            matcher,
            &self.stop_flag,
            &self.paused,
            &self.scan_gen,
            self.generation,
            Some(&self.keys),
            &HashSet::new(),
            None,
            &volumes,
            |batch| {
                if self.cancelled() {
                    return false;
                }
                let paths: Vec<PathBuf> = batch.iter().map(|d| d.path.clone()).collect();
                let count = batch.len();
                let _target = self.store.write();
                if self.cancelled() {
                    return false;
                }
                let mut delta = self.delta.write();
                for p in &paths {
                    delta.shadow_base_path(p);
                }
                merge_scanned_dirs(&mut delta.overlay_store, batch);
                delta.record_changes(count);
                true
            },
        );
        if self.cancelled() {
            return;
        }
        {
            let _target = self.store.write();
            if self.cancelled() {
                return;
            }
            let mut delta = self.delta.write();
            let current = self.matcher.read().clone();
            if !Arc::ptr_eq(matcher, &current) {
                delta.overlay_store.prune_no_compact(&current);
            }
            delta.overlay_store.maybe_compact();
            delta.overlay_store.shrink_to_fit();
        }
        self.refresh_prefix_counts();
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
        guard.merged = true;
    }

    fn mark_changed(&self) {
        self.last_updated_ts.store(now_unix_ts(), Ordering::Release);
        self.data_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn process(&self, batch: PendingEvents) -> bool {
        if batch.overflow {
            let guard = batch.rescan.map(|(_, guard)| guard).unwrap_or_else(|| {
                let guard = self.scan_guard();
                notify_status(&self.status_callback);
                guard
            });
            self.scan(None, guard);
            return false;
        }
        if let Some((dirs, guard)) = batch.rescan {
            self.scan(Some(dirs), guard);
        }
        let mmap_overlay = self.mmap_base_active();
        let mut changed = false;
        if !batch.removed.is_empty() {
            if mmap_overlay {
                let unknown: HashSet<_> = batch
                    .removed
                    .difference(&batch.removed_files)
                    .map(|path| normalize_path_for_match(path))
                    .collect();
                let base = self.mapped.read().clone();
                let removed_dirs = base
                    .as_ref()
                    .and_then(|mapped| mapped.matching_directory_keys(&unknown));
                let _target = self.store.write();
                if self.cancelled() {
                    return false;
                }
                let removals: Vec<_> = batch
                    .removed
                    .iter()
                    .filter(|path| {
                        self.covers_path(path)
                            && !path.ancestors().skip(1).any(|p| batch.removed.contains(p))
                    })
                    .map(|path| {
                        let key = normalize_path_for_match(path);
                        let is_file = batch.removed_files.contains(path)
                            || removed_dirs
                                .as_ref()
                                .is_some_and(|dirs| !dirs.contains_key(&key));
                        let exact_key = (is_file
                            && base
                                .as_ref()
                                .is_some_and(|base| base.contains_exact_file(&key)))
                        .then_some(key);
                        (path, is_file, exact_key)
                    })
                    .collect();
                if !removals.is_empty() {
                    let mut delta = self.delta.write();
                    for (path, is_file, exact_key) in removals {
                        delta.overlay_store.remove_path(path);
                        if let Some(key) = exact_key {
                            delta.shadow_base_file_key(key);
                        } else if !is_file {
                            delta.shadow_base_path(path);
                        }
                    }
                    delta.record_changes(batch.removed.len());
                    self.mark_changed();
                    changed = true;
                }
            } else {
                let mut store = self.store.write();
                if self.cancelled() {
                    return false;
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
        }
        for path in batch.paths {
            if self.cancelled() {
                return false;
            }
            if !mmap_overlay || self.covers_path(&path) {
                let recursive = batch.additions.contains(&path) || batch.removed.contains(&path);
                changed |= self.reconcile(&path, recursive);
            }
        }
        if changed {
            if mmap_overlay {
                self.refresh_prefix_counts();
            } else {
                self.search_engine.clear_refinement_cache();
            }
            notify_snapshot(&self.snapshot_callback);
        }
        changed
    }

    fn covers_path(&self, path: &Path) -> bool {
        let key = normalize_path_for_match(path);
        self.keys
            .iter()
            .any(|root| is_same_or_descendant(&key, root))
    }

    fn ancestors_allowed(&self, path: &Path, matcher: &ExclusionMatcher) -> bool {
        if !self.covers_path(path) {
            return false;
        }
        if is_configured_root(path, &self.keys) {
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
        let mmap_overlay = self.mmap_base_active();
        loop {
            if self.cancelled() {
                return false;
            }
            let matcher = self.matcher.read().clone();
            let known_dir = !recursive
                && if mmap_overlay {
                    // For already-indexed overlay dirs or mmap-backed dirs, avoid a
                    // full subtree re-walk on plain directory metadata changes.
                    true
                } else {
                    let store = self.store.read();
                    store
                        .dir_id_by_path(&normalize_path_for_match(path))
                        .is_some_and(|id| store.dirs()[id as usize].alive)
                };
            let plan = if self.ancestors_allowed(path, &matcher) {
                self.prepare_sync_path(
                    path,
                    &matcher,
                    known_dir,
                    is_configured_root(path, &self.keys),
                )
            } else {
                PathSyncPlan::Remove
            };
            if mmap_overlay {
                let _target = self.store.write();
                if self.cancelled() {
                    return false;
                }
                if !Arc::ptr_eq(&matcher, &self.matcher.read()) {
                    continue;
                }
                // Metadata-only dir updates never shadow Base subtree files; only full
                // subtree refreshes / removals or exact single-file changes do.
                enum ShadowKind {
                    None,
                    ExactFile,
                    DirSubtree,
                }
                let shadow = match &plan {
                    PathSyncPlan::Noop => ShadowKind::None,
                    PathSyncPlan::MergeDir(_) if !recursive && known_dir => ShadowKind::None,
                    PathSyncPlan::UpsertFile(..) => ShadowKind::ExactFile,
                    PathSyncPlan::MergeDir(_) | PathSyncPlan::Remove => ShadowKind::DirSubtree,
                };
                if matches!(shadow, ShadowKind::None) {
                    return false;
                }
                let exact_key = if matches!(shadow, ShadowKind::ExactFile) {
                    let key = normalize_path_for_match(path);
                    let base = self.mapped.read().clone();
                    base.as_ref()
                        .is_some_and(|base| base.contains_exact_file(&key))
                        .then_some(key)
                } else {
                    None
                };
                let mut delta = self.delta.write();
                match shadow {
                    ShadowKind::None => {}
                    ShadowKind::ExactFile => {
                        if let Some(key) = exact_key {
                            delta.shadow_base_file_key(key);
                        }
                    }
                    ShadowKind::DirSubtree => {
                        if !matches!(&plan, PathSyncPlan::Remove)
                            || !delta.is_path_masked(&normalize_path_for_match(path))
                        {
                            delta.shadow_base_path(path);
                        }
                    }
                }
                let _ = apply_plan_to_target(&mut delta.overlay_store, plan, recursive, path);
                delta.record_changes(1);
                self.mark_changed();
                return true;
            }
            let mut target = self.store.write();
            if self.cancelled() {
                return false;
            }
            if !Arc::ptr_eq(&matcher, &self.matcher.read()) {
                continue;
            }
            let changed = apply_plan_to_target(&mut target, plan, recursive, path);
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
                &self.volume_descriptors.read(),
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

fn apply_plan_to_target(
    target: &mut IndexStore,
    plan: PathSyncPlan,
    recursive: bool,
    path: &Path,
) -> bool {
    match plan {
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
            merge_scanned_dirs(target, scanned);
            true
        }
        PathSyncPlan::Noop => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn parallel_walk(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    explicit_root_keys: Option<&[String]>,
    volumes: &[VolumeDescriptor],
) -> Vec<ScannedDir> {
    let mut out = Vec::new();
    stream_walk_into(
        roots,
        matcher,
        stop_flag,
        paused,
        scan_gen,
        expected_gen,
        explicit_root_keys,
        &HashSet::new(),
        None,
        volumes,
        |batch| {
            out.extend(batch);
            true
        },
    );
    out
}

struct ScanBatchBuffer {
    dirs: Vec<ScannedDir>,
    files: usize,
}

struct BatchEmitter<'a> {
    pending: Mutex<ScanBatchBuffer>,
    tx: SyncSender<Vec<ScannedDir>>,
    stop_flag: &'a AtomicBool,
    paused: &'a AtomicBool,
    scan_gen: &'a AtomicU64,
    expected_gen: u64,
    receiver_dropped: AtomicBool,
}

impl BatchEmitter<'_> {
    fn cancelled(&self) -> bool {
        self.receiver_dropped.load(Ordering::Relaxed)
            || stop_or_stale(
                self.stop_flag,
                self.paused,
                self.scan_gen,
                self.expected_gen,
            )
    }

    fn push(&self, dir: ScannedDir) {
        let ready = {
            let mut pending = self.pending.lock();
            pending.files += dir.files.len();
            pending.dirs.push(dir);
            if pending.dirs.len() >= SCAN_BATCH_MAX_DIRS || pending.files >= SCAN_BATCH_MAX_FILES {
                let dirs = std::mem::take(&mut pending.dirs);
                pending.files = 0;
                Some(dirs)
            } else {
                None
            }
        };
        if let Some(batch) = ready
            && self.tx.send(batch).is_err()
        {
            self.receiver_dropped.store(true, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        let batch = {
            let mut pending = self.pending.lock();
            if pending.dirs.is_empty() {
                return;
            }
            pending.files = 0;
            std::mem::take(&mut pending.dirs)
        };
        let _ = self.tx.send(batch);
    }
}

#[inline]
fn stop_or_stale(
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
) -> bool {
    stop_flag.load(Ordering::Relaxed)
        || paused.load(Ordering::Relaxed)
        || scan_gen.load(Ordering::Relaxed) != expected_gen
}

/// Streams `ScannedDir` batches over a bounded channel while producer threads walk
/// on [`SCAN_RAYON_POOL`] (SSD) or a sequential HDD/removable thread. `on_batch` returns
/// `false` to abort consumption early.
#[allow(clippy::too_many_arguments)]
fn stream_walk_into<F>(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    explicit_root_keys: Option<&[String]>,
    skip: &HashSet<String>,
    failed: Option<&AtomicBool>,
    volumes: &[VolumeDescriptor],
    mut on_batch: F,
) where
    F: FnMut(Vec<ScannedDir>) -> bool,
{
    let (tx, rx) = mpsc::sync_channel(SCAN_BATCH_CHANNEL_CAP);
    std::thread::scope(|s| {
        s.spawn(|| {
            run_parallel_walk_batches(
                roots,
                matcher,
                stop_flag,
                paused,
                scan_gen,
                expected_gen,
                explicit_root_keys,
                skip,
                failed,
                volumes,
                tx,
            );
        });

        for batch in rx.iter() {
            if !on_batch(batch) {
                break;
            }
        }
        // Close the receiver before scope joins the producer so a full channel
        // never blocks producer senders after early cancellation.
        drop(rx);
    });
}

/// Returns `true` for mechanical HDDs (`incurs_seek_penalty == Some(true)`) or removable drives.
fn volume_prefers_sequential(root: &Path, volumes: &[VolumeDescriptor]) -> bool {
    if volumes.is_empty() {
        return false;
    }
    let matched: Option<&VolumeDescriptor> = match bind_root(root, volumes) {
        Some((id, _)) => volumes.iter().find(|v| v.identity == id),
        None => None,
    };
    matched.is_some_and(|v| v.incurs_seek_penalty == Some(true) || v.is_removable)
}

#[allow(clippy::too_many_arguments)]
fn run_parallel_walk_batches(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    stop_flag: &AtomicBool,
    paused: &AtomicBool,
    scan_gen: &AtomicU64,
    expected_gen: u64,
    explicit_root_keys: Option<&[String]>,
    skip: &HashSet<String>,
    failed: Option<&AtomicBool>,
    volumes: &[VolumeDescriptor],
    tx: SyncSender<Vec<ScannedDir>>,
) {
    let deduped = dedup_roots(roots.to_vec());
    let emitter = BatchEmitter {
        pending: Mutex::new(ScanBatchBuffer {
            dirs: Vec::new(),
            files: 0,
        }),
        tx,
        stop_flag,
        paused,
        scan_gen,
        expected_gen,
        receiver_dropped: AtomicBool::new(false),
    };

    let (mut ssd_roots, mut hdd_roots) = (Vec::new(), Vec::new());
    for root in &deduped {
        if volume_prefers_sequential(root, volumes) {
            hdd_roots.push(root.clone());
        } else {
            ssd_roots.push(root.clone());
        }
    }

    std::thread::scope(|outer| {
        if !hdd_roots.is_empty() {
            let emitter_ref = &emitter;
            let hdd = &hdd_roots;
            outer.spawn(move || {
                nianova_platform::set_current_thread_background_priority(true);
                walk_sequential_roots(hdd, matcher, emitter_ref, skip, failed, explicit_root_keys);
            });
        }
        if !ssd_roots.is_empty() {
            SCAN_RAYON_POOL.scope(|scope| {
                for root in &ssd_roots {
                    if emitter.cancelled() {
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
                    let emitter_ref = &emitter;
                    scope.spawn(move |s| {
                        walk_dir(
                            s,
                            root_clone,
                            name,
                            modified_ts,
                            is_hidden,
                            is_system,
                            matcher,
                            emitter_ref,
                            skip,
                            failed,
                        );
                    });
                }
            });
        }
    });

    emitter.flush();
}

/// Single-thread sequential depth-first walk for HDD / removable volumes (`concurrency = 1`).
/// Yields CPU every 64 directories so random read_dir bursts never saturate a spinning disk.
#[allow(clippy::too_many_arguments)]
fn walk_sequential_roots(
    roots: &[PathBuf],
    matcher: &ExclusionMatcher,
    emitter: &BatchEmitter<'_>,
    skip: &HashSet<String>,
    failed: Option<&AtomicBool>,
    explicit_root_keys: Option<&[String]>,
) {
    let mut dirs_processed = 0usize;
    for root in roots {
        if emitter.cancelled() {
            return;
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
        let mut stack = vec![(root.clone(), name, modified_ts, is_hidden, is_system)];
        while let Some((dir_path, dir_name, dir_mtime, dir_hidden, dir_system)) = stack.pop() {
            if emitter.cancelled() {
                return;
            }
            dirs_processed += 1;
            if dirs_processed.is_multiple_of(64) {
                std::thread::yield_now();
            }

            let mut files = Vec::new();
            let mut subdirs = Vec::new();
            let walk_result = nianova_platform::read_dir_entries(&dir_path, |entry| {
                if emitter.cancelled() {
                    return false;
                }
                if entry.is_reparse_point {
                    return true;
                }
                let child_path = dir_path.join(&entry.name);
                let (child_hidden, child_system) = (entry.is_hidden, entry.is_system);
                let child_mtime = entry.modified_ts;
                if entry.is_dir {
                    if !skip.is_empty() && skip.contains(&normalize_root_key(&child_path)) {
                        return true;
                    }
                    if matcher.should_exclude_child_dir(
                        &child_path,
                        &entry.name,
                        child_hidden,
                        child_system,
                    ) {
                        return true;
                    }
                    subdirs.push((
                        child_path,
                        entry.name,
                        child_mtime,
                        child_hidden,
                        child_system,
                    ));
                } else {
                    let ext = extract_extension(&entry.name).to_owned();
                    let size_bytes = entry.size_bytes;
                    if matcher.should_exclude_leaf_file(
                        &child_path,
                        &entry.name,
                        &ext,
                        size_bytes,
                        child_hidden,
                        child_system,
                    ) {
                        return true;
                    }
                    files.push(ScannedFile {
                        created_ts: (entry.created_ts > 0).then_some(entry.created_ts as u64),
                        category: FileCategory::from_extension(&ext, false),
                        name: entry.name,
                        ext,
                        size_bytes,
                        modified_ts: child_mtime,
                        is_hidden: child_hidden,
                        is_system: child_system,
                    });
                }
                true
            });
            if emitter.cancelled() {
                return;
            }
            if let Err(err) = walk_result {
                if let Some(failed) = failed {
                    failed.store(true, Ordering::Relaxed);
                }
                debug!("skipping unreadable dir {}: {err}", dir_path.display());
                continue;
            }
            emitter.push(ScannedDir {
                path: dir_path,
                name: dir_name,
                modified_ts: dir_mtime,
                is_hidden: dir_hidden,
                is_system: dir_system,
                files,
            });
            // Reverse-push so DFS visits entries in natural directory order.
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }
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
    emitter: &'scope BatchEmitter<'_>,
    skip: &'scope HashSet<String>,
    failed: Option<&'scope AtomicBool>,
) {
    if emitter.cancelled() {
        return;
    }

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    let walk_result = nianova_platform::read_dir_entries(&dir_path, |entry| {
        if emitter.cancelled() {
            return false;
        }
        if entry.is_reparse_point {
            return true;
        }

        let child_path = dir_path.join(&entry.name);
        let (child_hidden, child_system) = (entry.is_hidden, entry.is_system);
        let child_mtime = entry.modified_ts;

        if entry.is_dir {
            if !skip.is_empty() && skip.contains(&normalize_root_key(&child_path)) {
                return true;
            }
            if matcher.should_exclude_child_dir(
                &child_path,
                &entry.name,
                child_hidden,
                child_system,
            ) {
                return true;
            }
            subdirs.push((
                child_path,
                entry.name,
                child_mtime,
                child_hidden,
                child_system,
            ));
        } else {
            let ext = extract_extension(&entry.name).to_owned();
            let size_bytes = entry.size_bytes;
            if matcher.should_exclude_leaf_file(
                &child_path,
                &entry.name,
                &ext,
                size_bytes,
                child_hidden,
                child_system,
            ) {
                return true;
            }
            files.push(ScannedFile {
                created_ts: (entry.created_ts > 0).then_some(entry.created_ts as u64),
                category: FileCategory::from_extension(&ext, false),
                name: entry.name,
                ext,
                size_bytes,
                modified_ts: child_mtime,
                is_hidden: child_hidden,
                is_system: child_system,
            });
        }
        true
    });

    if emitter.cancelled() {
        return;
    }
    if let Err(err) = walk_result {
        if let Some(failed) = failed {
            failed.store(true, Ordering::Relaxed);
        }
        debug!("skipping unreadable dir {}: {err}", dir_path.display());
        return;
    }

    emitter.push(ScannedDir {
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
                s, sub_path, sub_name, sub_mtime, sub_hidden, sub_system, matcher, emitter, skip,
                failed,
            );
        });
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

fn entry_attributes(meta: &Metadata, _name: &str) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    let attrs = meta.file_attributes();
    (
        (attrs & FILE_ATTRIBUTE_HIDDEN) != 0,
        (attrs & FILE_ATTRIBUTE_SYSTEM) != 0,
    )
}

fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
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
