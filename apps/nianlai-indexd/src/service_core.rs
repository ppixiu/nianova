//! Platform-neutral read-only IPC server and hybrid USN/fallback indexing engine for `nianlai-indexd`.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use nianlai_ext_sdk::{FileCategory, SearchResultItem};
use nianlai_index::{
    CategoryCounts, ExclusionConfig, ExclusionMatcher, FallbackIndexEngine, IndexStore,
    SearchEngine, UsnVolumeIndex, category_counts_to_dto, exclusion_config_from_dto,
    rule_diff_to_dto,
};
use nianlai_ipc::{
    CategoryCountsDto, IndexModeDto, IndexRequest, IndexResponse, IndexStatusDto,
    IpcFrameError, PROTOCOL_VERSION, RuleDiffDto, SearchHitDto, VolumeBackendStatusDto,
    read_frame, write_frame,
};
use nianlai_platform::{
    PlatformIpcListener, PlatformIpcStream, USN_REASON_BASIC_INFO_CHANGE, USN_REASON_FILE_CREATE,
    USN_REASON_FILE_DELETE, USN_REASON_RENAME_NEW_NAME, UsnJournalCursor, UsnSnapshot,
    UsnUnavailableReason, read_ntfs_usn_changes, snapshot_ntfs_volume,
};
use parking_lot::{Condvar, Mutex, RwLock};
use tracing::{debug, info, warn};

/// Service version reported in IPC `Pong` and `Status` responses.
pub const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_CLIENTS: usize = 8;
const MAX_QUERY_LIMIT: usize = 1_000;
const MAX_ROOTS: usize = 64;
const MAX_RULES: usize = 512;
const MAX_MRU_BOOST: usize = 5_000;
/// Bounded idle read/write timeout per client stream so hung clients cannot pin a
/// `MAX_CLIENTS` slot and `stop()` finishes within <= 5s even with idle clients connected.
/// (`HybridIndexEngine` polls every 2s so healthy clients never idle out.)
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(5);
const USN_POLL_INTERVAL: Duration = Duration::from_millis(500);
const WAKE_CONNECT_TIMEOUT_MS: u32 = 500;
const USN_REASON_MASK: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE;

/// Runtime configuration for [`IndexdServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexdConfig {
    pub pipe_name: String,
    pub allowed_sid: Option<String>,
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ActiveRebuildGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ActiveRebuildGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct UsnWorker {
    stop_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl UsnWorker {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let (lock, cvar) = &*self.wake;
        *lock.lock() = true;
        cvar.notify_all();
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct VolumeLayout {
    usn_volumes: HashMap<String, Vec<PathBuf>>,
    fallback_roots: Vec<PathBuf>,
    statuses: Vec<VolumeBackendStatusDto>,
}

struct IndexdState {
    exclusion: RwLock<(ExclusionConfig, Arc<ExclusionMatcher>)>,
    roots: RwLock<Vec<PathBuf>>,
    paused: AtomicBool,
    pending_rebuild: AtomicBool,
    stop_flag: AtomicBool,
    rebuild_gen: AtomicU64,
    active_rebuilds: Arc<AtomicUsize>,
    rebuild_lock: Mutex<()>,
    lifecycle_lock: Mutex<()>,
    rebuild_threads: Mutex<Vec<JoinHandle<()>>>,
    usn_store: Arc<RwLock<IndexStore>>,
    usn_file_count: AtomicUsize,
    usn_dir_count: AtomicUsize,
    usn_last_updated_ts: AtomicI64,
    #[cfg(test)]
    rebuild_count: AtomicUsize,
    #[cfg(test)]
    disable_usn_for_test: AtomicBool,
    usn_workers: Mutex<HashMap<String, UsnWorker>>,
    volumes: RwLock<VolumeLayout>,
    fallback_engine: FallbackIndexEngine,
    search_engine: SearchEngine,
}

impl IndexdState {
    fn new() -> Result<Self> {
        let default_config = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
        };
        let matcher = Arc::new(
            ExclusionMatcher::compile(&default_config)
                .context("failed to compile default exclusion config")?,
        );
        let fallback_engine = FallbackIndexEngine::new(default_config.clone())
            .context("failed to initialize fallback index engine")?;
        Ok(Self {
            exclusion: RwLock::new((default_config, matcher)),
            roots: RwLock::new(Vec::new()),
            paused: AtomicBool::new(false),
            pending_rebuild: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            rebuild_gen: AtomicU64::new(0),
            active_rebuilds: Arc::new(AtomicUsize::new(0)),
            rebuild_lock: Mutex::new(()),
            lifecycle_lock: Mutex::new(()),
            rebuild_threads: Mutex::new(Vec::new()),
            usn_store: Arc::new(RwLock::new(IndexStore::new())),
            usn_file_count: AtomicUsize::new(0),
            usn_dir_count: AtomicUsize::new(0),
            usn_last_updated_ts: AtomicI64::new(0),
            #[cfg(test)]
            rebuild_count: AtomicUsize::new(0),
            #[cfg(test)]
            disable_usn_for_test: AtomicBool::new(false),
            usn_workers: Mutex::new(HashMap::new()),
            volumes: RwLock::new(VolumeLayout::default()),
            fallback_engine,
            search_engine: SearchEngine::new(),
        })
    }

    fn capture_ntfs_snapshot(
        &self,
        volume_root: &str,
    ) -> std::result::Result<UsnSnapshot, UsnUnavailableReason> {
        #[cfg(test)]
        if self.disable_usn_for_test.load(Ordering::Acquire) {
            return Err(UsnUnavailableReason::AccessDenied);
        }
        snapshot_ntfs_volume(volume_root, Some(&self.stop_flag))
    }

    fn store_usn_counts(&self, files: usize, dirs: usize) {
        self.usn_file_count.store(files, Ordering::Release);
        self.usn_dir_count.store(dirs, Ordering::Release);
    }

    fn handle_request(self: &Arc<Self>, req: IndexRequest) -> IndexResponse {
        match req {
            IndexRequest::Ping => IndexResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                service_version: SERVICE_VERSION.to_owned(),
            },
            IndexRequest::GetStatus => IndexResponse::Status(self.status_snapshot()),
            IndexRequest::SetRoots { roots } => {
                if roots.len() > MAX_ROOTS {
                    return IndexResponse::Error {
                        code: "too_many_roots".to_owned(),
                        message: format!("root count {} exceeds maximum {MAX_ROOTS}", roots.len()),
                    };
                }
                let mut validated = Vec::with_capacity(roots.len());
                for raw in &roots {
                    match validate_index_root(raw) {
                        Ok(path) => validated.push(path),
                        Err(message) => {
                            return IndexResponse::Error {
                                code: "invalid_root".to_owned(),
                                message,
                            };
                        }
                    }
                }
                let parsed = dedup_roots(validated);
                let workers_to_join = {
                    let _life = self.lifecycle_lock.lock();
                    let is_same = *self.roots.read() == parsed;
                    if is_same
                        && (self.paused.load(Ordering::Acquire)
                            || !self.volumes.read().statuses.is_empty()
                            || self.active_rebuilds.load(Ordering::Acquire) > 0
                            || parsed.is_empty())
                    {
                        return IndexResponse::Ack;
                    }
                    *self.roots.write() = parsed;
                    let next_gen = self.rebuild_gen.fetch_add(1, Ordering::AcqRel) + 1;
                    if self.paused.load(Ordering::Acquire) {
                        self.pending_rebuild.store(true, Ordering::Release);
                        let taken = self.take_and_signal_all_usn_workers();
                        {
                            let mut layout = self.volumes.write();
                            layout.usn_volumes.clear();
                            layout.fallback_roots.clear();
                            layout.statuses.clear();
                        }
                        self.usn_store.write().clear();
                        self.store_usn_counts(0, 0);
                        self.clear_fallback_engine();
                        taken
                    } else {
                        self.pending_rebuild.store(false, Ordering::Release);
                        if !self.stop_flag.load(Ordering::Acquire) {
                            self.spawn_full_rebuild_with_gen(next_gen);
                        }
                        Vec::new()
                    }
                };
                for mut worker in workers_to_join {
                    worker.join();
                }
                IndexResponse::Ack
            }
            IndexRequest::SetExclusions { config } => {
                if config.rules.len() > MAX_RULES {
                    return IndexResponse::Error {
                        code: "too_many_rules".to_owned(),
                        message: format!(
                            "exclusion rule count {} exceeds maximum {MAX_RULES}",
                            config.rules.len()
                        ),
                    };
                }
                let next = exclusion_config_from_dto(config);
                self.apply_exclusions(next)
            }
            IndexRequest::SetPaused { paused } => {
                let _life = self.lifecycle_lock.lock();
                let prev = self.paused.swap(paused, Ordering::AcqRel);
                self.fallback_engine.set_paused(paused);
                if paused {
                    if prev != paused && self.active_rebuilds.load(Ordering::Acquire) > 0 {
                        self.rebuild_gen.fetch_add(1, Ordering::AcqRel);
                        self.pending_rebuild.store(true, Ordering::Release);
                    }
                } else if prev {
                    if self.pending_rebuild.swap(false, Ordering::AcqRel) {
                        if !self.stop_flag.load(Ordering::Acquire) {
                            let next_gen = self.rebuild_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            self.spawn_full_rebuild_with_gen(next_gen);
                        }
                    } else {
                        self.wake_usn_workers();
                    }
                }
                IndexResponse::Ack
            }
            IndexRequest::TriggerRescan => {
                let _life = self.lifecycle_lock.lock();
                if self.paused.load(Ordering::Acquire) {
                    self.pending_rebuild.store(true, Ordering::Release);
                } else {
                    self.pending_rebuild.store(false, Ordering::Release);
                    if !self.stop_flag.load(Ordering::Acquire) {
                        let next_gen = self.rebuild_gen.fetch_add(1, Ordering::AcqRel) + 1;
                        self.spawn_full_rebuild_with_gen(next_gen);
                    }
                }
                IndexResponse::Ack
            }
            IndexRequest::Query {
                request_id,
                query,
                category,
                limit,
                mru_boost,
            } => {
                let (hits, counts) = self.execute_query(&query, category, limit, mru_boost);
                IndexResponse::QueryResult {
                    request_id,
                    hits,
                    counts,
                }
            }
        }
    }

    fn apply_exclusions(self: &Arc<Self>, next: ExclusionConfig) -> IndexResponse {
        let new_matcher = match ExclusionMatcher::compile(&next) {
            Ok(m) => Arc::new(m),
            Err(err) => {
                return IndexResponse::Error {
                    code: "E_INVALID_EXCLUSION".to_owned(),
                    message: err.to_string(),
                };
            }
        };

        let (diff, should_rescan_usn, affected_usn_vols) = {
            let mut excl_guard = self.exclusion.write();
            if excl_guard.0 == next {
                return IndexResponse::ExclusionsApplied(RuleDiffDto {
                    has_additions: false,
                    has_removals: false,
                    needs_full_rescan: false,
                    removed_dirs: Vec::new(),
                    newly_excluded_count: 0,
                });
            }
            let diff = excl_guard.0.diff(&next);
            excl_guard.0 = next.clone();
            excl_guard.1 = Arc::clone(&new_matcher);

            let mut total_pruned = 0usize;
            if diff.has_additions {
                let (pruned, fc, dc) = {
                    let mut store = self.usn_store.write();
                    let pruned = store.prune(&new_matcher);
                    (pruned, store.len(), store.dir_count())
                };
                self.store_usn_counts(fc, dc);
                total_pruned += pruned;
                if pruned > 0 {
                    self.usn_last_updated_ts
                        .store(now_unix_ts(), Ordering::Release);
                }
            }

            let has_fallback = !self.volumes.read().fallback_roots.is_empty();
            if has_fallback {
                match self.fallback_engine.apply_exclusion_config(next) {
                    Ok(fb_diff) => total_pruned += fb_diff.newly_excluded_count,
                    Err(err) => {
                        return IndexResponse::Error {
                            code: "E_INVALID_EXCLUSION".to_owned(),
                            message: err.to_string(),
                        };
                    }
                }
            } else if let Err(err) = self.fallback_engine.sync_config_only(next) {
                return IndexResponse::Error {
                    code: "E_INVALID_EXCLUSION".to_owned(),
                    message: err.to_string(),
                };
            }

            let mut diff = diff;
            diff.newly_excluded_count = total_pruned;

            let should_rescan = !self.paused.load(Ordering::Acquire)
                && (diff.needs_full_rescan || !diff.removed_dirs.is_empty());
            let affected = if should_rescan {
                self.affected_usn_volumes(&diff)
            } else {
                Vec::new()
            };
            (diff, should_rescan, affected)
        };

        if should_rescan_usn && !affected_usn_vols.is_empty() {
            let _life = self.lifecycle_lock.lock();
            if !self.stop_flag.load(Ordering::Acquire) && !self.paused.load(Ordering::Acquire) {
                let expected_gen = self.rebuild_gen.load(Ordering::Acquire);
                self.spawn_usn_volume_rebuild(affected_usn_vols, expected_gen);
            }
        }

        IndexResponse::ExclusionsApplied(rule_diff_to_dto(&diff))
    }

    fn affected_usn_volumes(&self, diff: &nianlai_index::RuleDiff) -> Vec<String> {
        let layout = self.volumes.read();
        if layout.usn_volumes.is_empty() {
            return Vec::new();
        }
        if diff.needs_full_rescan {
            let mut vols: Vec<String> = layout.usn_volumes.keys().cloned().collect();
            vols.sort();
            return vols;
        }
        let mut affected = HashSet::new();
        for dir in &diff.removed_dirs {
            let dir_key = normalize_match_key(&dir.to_string_lossy());
            for (vol, roots) in &layout.usn_volumes {
                if roots.iter().any(|r| {
                    let root_key = normalize_match_key(&r.to_string_lossy());
                    is_same_or_descendant(&dir_key, &root_key)
                        || is_same_or_descendant(&root_key, &dir_key)
                }) {
                    affected.insert(vol.clone());
                }
            }
        }
        let mut vols: Vec<String> = affected.into_iter().collect();
        vols.sort();
        vols
    }

    fn status_snapshot(&self) -> IndexStatusDto {
        let is_paused = self.paused.load(Ordering::Acquire);
        let (has_fallback, volumes) = {
            let layout = self.volumes.read();
            (!layout.fallback_roots.is_empty(), layout.statuses.clone())
        };
        let usn_files = self.usn_file_count.load(Ordering::Acquire);
        let usn_dirs = self.usn_dir_count.load(Ordering::Acquire);
        let fb_stats = self.fallback_engine.stats();
        let file_count = usn_files + if has_fallback { fb_stats.file_count } else { 0 };
        let dir_count = usn_dirs + if has_fallback { fb_stats.dir_count } else { 0 };
        let last_updated_ts = self
            .usn_last_updated_ts
            .load(Ordering::Acquire)
            .max(if has_fallback {
                fb_stats.last_updated_ts
            } else {
                0
            });
        let is_scanning = self.active_rebuilds.load(Ordering::Acquire) > 0
            || (has_fallback && fb_stats.is_scanning);
        let mode = if is_paused {
            IndexModeDto::Paused
        } else {
            IndexModeDto::ServiceConnected
        };

        IndexStatusDto {
            mode,
            file_count,
            dir_count,
            last_updated_ts,
            is_paused,
            is_scanning,
            volumes,
            service_version: SERVICE_VERSION.to_owned(),
        }
    }

    fn execute_query(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mut mru_boost: Vec<(String, i64)>,
    ) -> (Vec<SearchHitDto>, CategoryCountsDto) {
        let limit = limit.min(MAX_QUERY_LIMIT);
        mru_boost.truncate(MAX_MRU_BOOST);

        let (has_usn, has_fb) = {
            let layout = self.volumes.read();
            (!layout.usn_volumes.is_empty(), !layout.fallback_roots.is_empty())
        };
        if !has_usn && !has_fb {
            return (Vec::new(), CategoryCountsDto::default());
        }

        let mru_map: HashMap<String, i64> = mru_boost.into_iter().collect();

        if !has_usn {
            let fb_gen = self.fallback_engine.next_query_gen();
            let (items, counts) = self
                .fallback_engine
                .search_with_scores(query, category, limit, &mru_map, fb_gen)
                .unwrap_or_default();
            let hits = items
                .into_iter()
                .map(|(mut item, score)| {
                    item.score = score;
                    SearchHitDto { item, score }
                })
                .collect();
            return (hits, category_counts_to_dto(counts));
        }

        let dummy_gen = AtomicU64::new(1);
        let (usn_items, usn_counts) = {
            let store = self.usn_store.read();
            self.search_engine
                .search_with_scores(&store, query, category, limit, &mru_map, &dummy_gen, 1)
                .unwrap_or_default()
        };

        if !has_fb {
            let hits = usn_items
                .into_iter()
                .map(|(mut item, score)| {
                    item.score = score;
                    SearchHitDto { item, score }
                })
                .collect();
            return (hits, category_counts_to_dto(usn_counts));
        }

        let fb_gen = self.fallback_engine.next_query_gen();
        let (fb_items, fb_counts) = self
            .fallback_engine
            .search_with_scores(query, category, limit, &mru_map, fb_gen)
            .unwrap_or_default();

        let (hits, counts) = merge_scored_hits(usn_items, usn_counts, fb_items, fb_counts, limit);
        (hits, category_counts_to_dto(counts))
    }

    fn spawn_full_rebuild_with_gen(self: &Arc<Self>, my_gen: u64) {
        self.active_rebuilds.fetch_add(1, Ordering::AcqRel);
        let state = Arc::clone(self);
        let spawn_res = std::thread::Builder::new()
            .name("nianlai-indexd-rebuild".into())
            .spawn(move || {
                let _guard = ActiveRebuildGuard {
                    counter: Arc::clone(&state.active_rebuilds),
                };
                state.run_full_rebuild(my_gen);
            });
        match spawn_res {
            Ok(handle) => self.push_rebuild_handle(handle),
            Err(err) => {
                self.active_rebuilds.fetch_sub(1, Ordering::AcqRel);
                warn!("failed to spawn indexd rebuild thread: {err}");
            }
        }
    }

    fn run_full_rebuild(self: &Arc<Self>, my_gen: u64) {
        let _lock = self.rebuild_lock.lock();
        if self.stop_flag.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.rebuild_gen.load(Ordering::Acquire) != my_gen
        {
            return;
        }
        #[cfg(test)]
        self.rebuild_count.fetch_add(1, Ordering::AcqRel);

        let roots = self.roots.read().clone();
        if roots.is_empty() {
            let old_workers = {
                let _life = self.lifecycle_lock.lock();
                if self.stop_flag.load(Ordering::Acquire)
                    || self.paused.load(Ordering::Acquire)
                    || self.rebuild_gen.load(Ordering::Acquire) != my_gen
                {
                    return;
                }
                self.usn_store.write().clear();
                self.store_usn_counts(0, 0);
                {
                    let mut layout = self.volumes.write();
                    layout.usn_volumes.clear();
                    layout.fallback_roots.clear();
                    layout.statuses.clear();
                }
                let prev = self.take_and_signal_all_usn_workers();
                self.clear_fallback_engine();
                prev
            };
            for mut worker in old_workers {
                worker.join();
            }
            return;
        }

        let groups = split_roots_by_volume(&roots);
        let mut usn_snapshots = Vec::new();
        let mut fallback_roots = Vec::new();
        let mut statuses = Vec::new();

        for (vol_opt, vol_roots) in groups {
            if self.stop_flag.load(Ordering::Acquire)
                || self.paused.load(Ordering::Acquire)
                || self.rebuild_gen.load(Ordering::Acquire) != my_gen
            {
                return;
            }
            match vol_opt {
                Some(volume_root) => {
                    match self.capture_ntfs_snapshot(&volume_root) {
                        Ok(snapshot) => {
                            info!(
                                volume = %volume_root,
                                entries = snapshot.entries.len(),
                                "captured NTFS USN/MFT volume snapshot"
                            );
                            statuses.push(VolumeBackendStatusDto::UsnMft {
                                volume: volume_root.clone(),
                            });
                            usn_snapshots.push((volume_root, vol_roots, snapshot));
                        }
                        Err(reason) => {
                            debug!(
                                volume = %volume_root,
                                reason = %reason,
                                "NTFS USN unavailable; using directory fallback"
                            );
                            statuses.push(VolumeBackendStatusDto::DirFallback {
                                volume: volume_root,
                                reason: reason.to_string(),
                            });
                            fallback_roots.extend(vol_roots);
                        }
                    }
                }
                None => {
                    for root in &vol_roots {
                        statuses.push(VolumeBackendStatusDto::DirFallback {
                            volume: root.to_string_lossy().into_owned(),
                            reason: "unsupported volume path for NTFS USN".to_owned(),
                        });
                    }
                    fallback_roots.extend(vol_roots);
                }
            }
        }

        statuses.sort_by(|a, b| status_sort_key(a).cmp(status_sort_key(b)));

        // Build the replacement arena completely outside `usn_store.write()` and `lifecycle_lock`
        // so `GetStatus` and `Query` remain responsive during large MFT snapshot builds.
        let matcher_at_start = Arc::clone(&self.exclusion.read().1);
        let mut fresh_store = IndexStore::new();
        let mut built_volumes = Vec::with_capacity(usn_snapshots.len());
        for (volume_root, vol_roots, snapshot) in usn_snapshots {
            if self.stop_flag.load(Ordering::Acquire)
                || self.paused.load(Ordering::Acquire)
                || self.rebuild_gen.load(Ordering::Acquire) != my_gen
            {
                return;
            }
            let cursor = snapshot.cursor.clone();
            let usn_index =
                UsnVolumeIndex::from_snapshot(snapshot, &vol_roots, &matcher_at_start, &mut fresh_store);
            built_volumes.push((volume_root, vol_roots, usn_index, cursor));
        }

        let old_workers = {
            let _life = self.lifecycle_lock.lock();
            if self.stop_flag.load(Ordering::Acquire)
                || self.paused.load(Ordering::Acquire)
                || self.rebuild_gen.load(Ordering::Acquire) != my_gen
            {
                return;
            }

            let current_matcher = Arc::clone(&self.exclusion.read().1);
            if !Arc::ptr_eq(&matcher_at_start, &current_matcher) {
                fresh_store.prune(&current_matcher);
            }

            let (fc, dc) = {
                let mut store = self.usn_store.write();
                *store = fresh_store;
                (store.len(), store.dir_count())
            };
            self.store_usn_counts(fc, dc);

            let mut usn_volume_roots = HashMap::new();
            let mut new_workers = HashMap::new();
            for (volume_root, vol_roots, usn_index, cursor) in built_volumes {
                usn_volume_roots.insert(volume_root.clone(), vol_roots.clone());
                if let Some(worker) = self.spawn_usn_worker(
                    volume_root.clone(),
                    vol_roots,
                    usn_index,
                    cursor,
                    my_gen,
                ) {
                    new_workers.insert(volume_root, worker);
                }
            }

            if !usn_volume_roots.is_empty() {
                self.usn_last_updated_ts
                    .store(now_unix_ts(), Ordering::Release);
            }

            {
                let mut layout = self.volumes.write();
                layout.usn_volumes = usn_volume_roots;
                layout.fallback_roots = fallback_roots.clone();
                layout.statuses = statuses;
            }

            let prev = std::mem::replace(&mut *self.usn_workers.lock(), new_workers);
            for worker in prev.values() {
                worker.signal_stop();
            }

            if fallback_roots.is_empty() {
                self.clear_fallback_engine();
            } else {
                self.fallback_engine.set_paused(false);
                self.fallback_engine.start_full_scan(fallback_roots);
            }
            prev.into_values().collect::<Vec<_>>()
        };

        for mut worker in old_workers {
            worker.join();
        }
    }

    fn spawn_usn_volume_rebuild(self: &Arc<Self>, volumes: Vec<String>, expected_gen: u64) {
        self.active_rebuilds.fetch_add(1, Ordering::AcqRel);
        let state = Arc::clone(self);
        let spawn_res = std::thread::Builder::new()
            .name("nianlai-indexd-usn-rescan".into())
            .spawn(move || {
                let _guard = ActiveRebuildGuard {
                    counter: Arc::clone(&state.active_rebuilds),
                };
                state.run_usn_volume_rebuild(volumes, expected_gen);
            });
        match spawn_res {
            Ok(handle) => self.push_rebuild_handle(handle),
            Err(err) => {
                self.active_rebuilds.fetch_sub(1, Ordering::AcqRel);
                warn!("failed to spawn USN volume rescan thread: {err}");
            }
        }
    }

    fn run_usn_volume_rebuild(self: &Arc<Self>, volumes: Vec<String>, expected_gen: u64) {
        let _lock = self.rebuild_lock.lock();
        if self.stop_flag.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }

        let current_usn: HashMap<String, Vec<PathBuf>> = {
            let layout = self.volumes.read();
            volumes
                .into_iter()
                .filter_map(|vol| layout.usn_volumes.get(&vol).cloned().map(|r| (vol, r)))
                .collect()
        };
        if current_usn.is_empty() {
            return;
        }

        // Snapshot all affected volumes without holding lifecycle/store locks.
        let mut rebuilt = Vec::new();
        let mut failed = Vec::new();
        for (volume_root, vol_roots) in current_usn {
            if self.stop_flag.load(Ordering::Acquire)
                || self.paused.load(Ordering::Acquire)
                || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
            {
                return;
            }
            match self.capture_ntfs_snapshot(&volume_root) {
                Ok(snapshot) => rebuilt.push((volume_root, vol_roots, snapshot)),
                Err(reason) => failed.push((volume_root, vol_roots, reason)),
            }
        }

        if self.stop_flag.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }

        // Stop and join affected workers outside `lifecycle_lock`.
        let affected_names: Vec<String> = rebuilt
            .iter()
            .map(|(v, _, _)| v.clone())
            .chain(failed.iter().map(|(v, _, _)| v.clone()))
            .collect();
        self.stop_specific_usn_workers(&affected_names);

        let _life = self.lifecycle_lock.lock();
        if self.stop_flag.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }

        let matcher = Arc::clone(&self.exclusion.read().1);
        let mut new_workers = Vec::new();
        let (fc, dc) = {
            let mut store = self.usn_store.write();
            for (volume_root, vol_roots, snapshot) in rebuilt {
                for root in &vol_roots {
                    store.remove_path(root);
                }
                let cursor = snapshot.cursor.clone();
                let usn_index =
                    UsnVolumeIndex::from_snapshot(snapshot, &vol_roots, &matcher, &mut store);
                if let Some(worker) = self.spawn_usn_worker(
                    volume_root.clone(),
                    vol_roots,
                    usn_index,
                    cursor,
                    expected_gen,
                ) {
                    new_workers.push((volume_root, worker));
                }
            }
            for (_, vol_roots, _) in &failed {
                for root in vol_roots {
                    store.remove_path(root);
                }
            }
            (store.len(), store.dir_count())
        };
        self.store_usn_counts(fc, dc);
        self.usn_last_updated_ts
            .store(now_unix_ts(), Ordering::Release);

        {
            let mut workers = self.usn_workers.lock();
            for (vol, worker) in new_workers {
                workers.insert(vol, worker);
            }
        }

        if !failed.is_empty() {
            let updated_fallback_roots = {
                let mut layout = self.volumes.write();
                for (volume_root, vol_roots, reason) in failed {
                    layout.usn_volumes.remove(&volume_root);
                    set_volume_status_fallback(
                        &mut layout.statuses,
                        &volume_root,
                        reason.to_string(),
                    );
                    layout.fallback_roots.extend(vol_roots);
                }
                layout
                    .statuses
                    .sort_by(|a, b| status_sort_key(a).cmp(status_sort_key(b)));
                layout.fallback_roots = dedup_roots(std::mem::take(&mut layout.fallback_roots));
                layout.fallback_roots.clone()
            };
            if !updated_fallback_roots.is_empty() {
                self.fallback_engine.set_paused(false);
                self.fallback_engine.start_full_scan(updated_fallback_roots);
            }
        }
    }

    fn spawn_usn_worker(
        self: &Arc<Self>,
        volume_root: String,
        vol_roots: Vec<PathBuf>,
        mut usn_index: UsnVolumeIndex,
        mut cursor: UsnJournalCursor,
        my_gen: u64,
    ) -> Option<UsnWorker> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_stop = Arc::clone(&stop_flag);
        let worker_wake = Arc::clone(&wake);
        let state = Arc::clone(self);
        let thread_name = format!(
            "nianlai-indexd-usn-{}",
            volume_root
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        );

        let res = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire)
                    && !state.stop_flag.load(Ordering::Acquire)
                    && state.rebuild_gen.load(Ordering::Acquire) == my_gen
                {
                    wait_poll_interval(&worker_wake, &worker_stop, USN_POLL_INTERVAL);
                    if worker_stop.load(Ordering::Acquire)
                        || state.stop_flag.load(Ordering::Acquire)
                        || state.rebuild_gen.load(Ordering::Acquire) != my_gen
                    {
                        break;
                    }
                    if state.paused.load(Ordering::Acquire) {
                        continue;
                    }

                    match read_ntfs_usn_changes(&volume_root, &cursor, USN_REASON_MASK) {
                        Ok((next_cursor, events)) => {
                            cursor = next_cursor;
                            if !events.is_empty() {
                                let matcher = Arc::clone(&state.exclusion.read().1);
                                let (changed, fc, dc) = {
                                    let mut store = state.usn_store.write();
                                    let changed =
                                        usn_index.apply_events(&events, &matcher, &mut store);
                                    (changed, store.len(), store.dir_count())
                                };
                                if changed {
                                    state.store_usn_counts(fc, dc);
                                    state
                                        .usn_last_updated_ts
                                        .store(now_unix_ts(), Ordering::Release);
                                }
                            }
                        }
                        Err(reason) => {
                            if matches!(reason, UsnUnavailableReason::JournalInactive) {
                                warn!(volume = %volume_root, "USN journal became inactive; falling back to directory index");
                            } else {
                                warn!(volume = %volume_root, reason = %reason, "USN poll failed; falling back to directory index");
                            }
                            state.transition_volume_to_fallback(
                                &volume_root,
                                &vol_roots,
                                reason.to_string(),
                                my_gen,
                                &worker_stop,
                            );
                            break;
                        }
                    }
                }
            });

        match res {
            Ok(handle) => Some(UsnWorker {
                stop_flag,
                wake,
                handle: Some(handle),
            }),
            Err(err) => {
                warn!("failed to spawn USN poll thread: {err}");
                None
            }
        }
    }

    fn transition_volume_to_fallback(
        self: &Arc<Self>,
        volume_root: &str,
        vol_roots: &[PathBuf],
        reason: String,
        expected_gen: u64,
        worker_stop: &AtomicBool,
    ) {
        let Some(_lock) = self.try_lock_rebuild_unless_stopped(worker_stop, expected_gen) else {
            return;
        };
        let _life = self.lifecycle_lock.lock();
        if self.stop_flag.load(Ordering::Acquire)
            || worker_stop.load(Ordering::Acquire)
            || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }

        let updated_fallback_roots = {
            let mut layout = self.volumes.write();
            if layout.usn_volumes.remove(volume_root).is_none() {
                return;
            }
            let (fc, dc) = {
                let mut store = self.usn_store.write();
                for root in vol_roots {
                    store.remove_path(root);
                }
                (store.len(), store.dir_count())
            };
            self.store_usn_counts(fc, dc);
            self.usn_last_updated_ts
                .store(now_unix_ts(), Ordering::Release);

            set_volume_status_fallback(&mut layout.statuses, volume_root, reason);
            layout
                .statuses
                .sort_by(|a, b| status_sort_key(a).cmp(status_sort_key(b)));
            layout.fallback_roots.extend(vol_roots.iter().cloned());
            layout.fallback_roots = dedup_roots(std::mem::take(&mut layout.fallback_roots));
            layout.fallback_roots.clone()
        };

        if !self.paused.load(Ordering::Acquire) && !updated_fallback_roots.is_empty() {
            self.fallback_engine.set_paused(false);
            self.fallback_engine.start_full_scan(updated_fallback_roots);
        }
    }

    fn try_lock_rebuild_unless_stopped(
        &self,
        worker_stop: &AtomicBool,
        expected_gen: u64,
    ) -> Option<parking_lot::MutexGuard<'_, ()>> {
        loop {
            if let Some(guard) = self.rebuild_lock.try_lock() {
                return Some(guard);
            }
            if worker_stop.load(Ordering::Acquire)
                || self.stop_flag.load(Ordering::Acquire)
                || self.rebuild_gen.load(Ordering::Acquire) != expected_gen
            {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn clear_fallback_engine(&self) {
        self.fallback_engine.stop_and_clear_files();
    }

    fn push_rebuild_handle(&self, handle: JoinHandle<()>) {
        let mut threads = self.rebuild_threads.lock();
        threads.retain(|h| !h.is_finished());
        threads.push(handle);
    }

    fn take_and_signal_all_usn_workers(&self) -> Vec<UsnWorker> {
        let workers = std::mem::take(&mut *self.usn_workers.lock());
        for worker in workers.values() {
            worker.signal_stop();
        }
        workers.into_values().collect()
    }

    fn stop_specific_usn_workers(&self, volume_names: &[String]) {
        let mut stopped = Vec::with_capacity(volume_names.len());
        {
            let mut workers = self.usn_workers.lock();
            for vol in volume_names {
                if let Some(worker) = workers.remove(vol) {
                    worker.signal_stop();
                    stopped.push(worker);
                }
            }
        }
        for mut worker in stopped {
            worker.join();
        }
    }

    fn wake_usn_workers(&self) {
        let workers = self.usn_workers.lock();
        for worker in workers.values() {
            let (lock, cvar) = &*worker.wake;
            *lock.lock() = true;
            cvar.notify_all();
        }
    }

    fn stop_all(&self) {
        let workers = {
            let _life = self.lifecycle_lock.lock();
            self.stop_flag.store(true, Ordering::Release);
            self.rebuild_gen.fetch_add(1, Ordering::AcqRel);
            let taken = self.take_and_signal_all_usn_workers();
            self.fallback_engine.stop();
            taken
        };

        for mut worker in workers {
            worker.join();
        }

        let mut rebuilds = std::mem::take(&mut *self.rebuild_threads.lock());
        for handle in rebuilds.drain(..) {
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Read-only Named Pipe IPC server powering `nianlai-indexd`.
pub struct IndexdServer {
    listener: PlatformIpcListener,
    pipe_name: String,
    state: Arc<IndexdState>,
    active_clients: Arc<AtomicUsize>,
    client_threads: Mutex<Vec<JoinHandle<()>>>,
    accept_running: AtomicBool,
}

impl IndexdServer {
    /// Forces the directory-fallback backend in unit tests so elevated runners
    /// (e.g. GitHub Actions `windows-latest`) do not enumerate the entire `C:\`
    /// `$MFT` when indexing a small `TempDir`.
    #[cfg(test)]
    pub(crate) fn without_usn(self) -> Self {
        self.state
            .disable_usn_for_test
            .store(true, Ordering::Release);
        self
    }

    /// Binds a new IPC listener using `config`.
    pub fn bind(config: IndexdConfig) -> Result<Self> {
        let listener = PlatformIpcListener::bind(&config.pipe_name, config.allowed_sid.as_deref())
            .with_context(|| format!("failed to bind IPC pipe {:?}", config.pipe_name))?;
        let state = Arc::new(IndexdState::new()?);
        Ok(Self {
            pipe_name: listener.pipe_name().to_owned(),
            listener,
            state,
            active_clients: Arc::new(AtomicUsize::new(0)),
            client_threads: Mutex::new(Vec::new()),
            accept_running: AtomicBool::new(false),
        })
    }

    /// Returns the validated logical pipe name bound by this server.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Runs the blocking accept loop until [`Self::stop`] is called.
    pub fn run(&self) {
        self.accept_running.store(true, Ordering::Release);
        info!(pipe = %self.pipe_name, version = SERVICE_VERSION, "nianlai-indexd IPC server listening");

        while !self.state.stop_flag.load(Ordering::Acquire) {
            let stream = match self.listener.accept() {
                Ok(s) => s,
                Err(err) => {
                    if self.state.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    warn!(error = %err, "IPC accept failed");
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };

            if self.state.stop_flag.load(Ordering::Acquire) {
                drop(stream);
                break;
            }

            let _ = stream.set_io_timeout(Some(CLIENT_IO_TIMEOUT));

            if self
                .active_clients
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    (cur < MAX_CLIENTS).then_some(cur + 1)
                })
                .is_err()
            {
                warn!(
                    max_clients = MAX_CLIENTS,
                    "rejecting IPC client because connection limit is reached"
                );
                drop(stream);
                continue;
            }

            let guard = ActiveClientGuard(Arc::clone(&self.active_clients));
            let state = Arc::clone(&self.state);
            let spawn_res = std::thread::Builder::new()
                .name("nianlai-indexd-client".into())
                .spawn(move || {
                    let _guard = guard;
                    handle_client(stream, state);
                });
            match spawn_res {
                Ok(handle) => {
                    let mut threads = self.client_threads.lock();
                    threads.retain(|h| !h.is_finished());
                    threads.push(handle);
                }
                Err(err) => {
                    warn!(error = %err, "failed to spawn IPC client thread");
                }
            }
        }

        self.accept_running.store(false, Ordering::Release);
        info!(pipe = %self.pipe_name, "nianlai-indexd IPC server accept loop stopped");
    }

    /// Signals shutdown, stops background indexing workers, joins client threads (bounded by
    /// `CLIENT_IO_TIMEOUT` so non-elevated recycle-mode pipe handles are returned before the
    /// wake connect), and wakes the blocking `accept()` call.
    pub fn stop(&self) {
        self.state.stop_all();
        self.join_client_threads();
        if self.accept_running.load(Ordering::Acquire) {
            // Wake the blocking ConnectNamedPipe call cleanly after client handles drop.
            let _ = PlatformIpcStream::connect(self.pipe_name(), WAKE_CONNECT_TIMEOUT_MS);
        }
    }

    fn join_client_threads(&self) {
        let mut threads = std::mem::take(&mut *self.client_threads.lock());
        for handle in threads.drain(..) {
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }

    /// Spawns [`Self::run`] on a background thread and returns a RAII handle for clean shutdown.
    pub fn start_background(self) -> Result<IndexdHandle> {
        let server = Arc::new(self);
        let thread_server = Arc::clone(&server);
        let handle = std::thread::Builder::new()
            .name("nianlai-indexd-accept".into())
            .spawn(move || thread_server.run())
            .context("failed to spawn indexd accept thread")?;
        Ok(IndexdHandle {
            server,
            accept_thread: Some(handle),
        })
    }
}

/// Handle owning a background [`IndexdServer`] accept thread.
pub struct IndexdHandle {
    server: Arc<IndexdServer>,
    accept_thread: Option<JoinHandle<()>>,
}

impl IndexdHandle {
    /// Stops the server and joins its worker, client, and accept threads.
    pub fn stop(&mut self) {
        self.server.stop();
        if let Some(handle) = self.accept_thread.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for IndexdHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(mut stream: PlatformIpcStream, state: Arc<IndexdState>) {
    while !state.stop_flag.load(Ordering::Acquire) {
        let req: IndexRequest = match read_frame(&mut stream) {
            Ok(req) => req,
            Err(IpcFrameError::Io(ref err)) if err.kind() == ErrorKind::UnexpectedEof => {
                debug!("IPC client disconnected cleanly");
                break;
            }
            Err(IpcFrameError::Io(ref err)) if err.kind() == ErrorKind::TimedOut => {
                debug!("IPC client read timed out; closing idle or stopped connection");
                break;
            }
            Err(err) => {
                warn!(error = %err, "closing IPC client after malformed or invalid frame");
                break;
            }
        };

        if state.stop_flag.load(Ordering::Acquire) {
            break;
        }
        let resp = state.handle_request(req);
        if let Err(err) = write_frame(&mut stream, &resp) {
            debug!(error = %err, "failed to write IPC response; closing client");
            break;
        }
    }
}

fn wait_poll_interval(wake: &(Mutex<bool>, Condvar), stop_flag: &AtomicBool, timeout: Duration) {
    let (lock, cvar) = wake;
    let mut signaled = lock.lock();
    if !*signaled && !stop_flag.load(Ordering::Acquire) {
        let _ = cvar.wait_for(&mut signaled, timeout);
    }
    *signaled = false;
}

fn status_sort_key(status: &VolumeBackendStatusDto) -> &str {
    match status {
        VolumeBackendStatusDto::UsnMft { volume } => volume,
        VolumeBackendStatusDto::DirFallback { volume, .. } => volume,
    }
}

fn set_volume_status_fallback(
    statuses: &mut Vec<VolumeBackendStatusDto>,
    volume_root: &str,
    reason: String,
) {
    for entry in statuses.iter_mut() {
        if let VolumeBackendStatusDto::UsnMft { volume } = entry
            && volume == volume_root
        {
            *entry = VolumeBackendStatusDto::DirFallback {
                volume: volume_root.to_owned(),
                reason,
            };
            return;
        }
    }
    statuses.push(VolumeBackendStatusDto::DirFallback {
        volume: volume_root.to_owned(),
        reason,
    });
}

fn merge_scored_hits(
    usn_items: Vec<(SearchResultItem, i64)>,
    usn_counts: CategoryCounts,
    fb_items: Vec<(SearchResultItem, i64)>,
    fb_counts: CategoryCounts,
    limit: usize,
) -> (Vec<SearchHitDto>, CategoryCounts) {
    let mut counts = usn_counts;
    counts.merge(fb_counts);

    let mut by_key: HashMap<String, (SearchResultItem, i64)> =
        HashMap::with_capacity(usn_items.len() + fb_items.len());

    for (mut item, score) in usn_items.into_iter().chain(fb_items) {
        let key = item_dedup_key(&item);
        item.score = score;
        match by_key.get_mut(&key) {
            Some((existing_item, existing_score)) => {
                if score > *existing_score {
                    decrement_category(
                        &mut counts,
                        existing_item.file_entry.as_ref().map(|e| e.category),
                    );
                    *existing_score = score;
                    *existing_item = item;
                } else {
                    decrement_category(
                        &mut counts,
                        item.file_entry.as_ref().map(|e| e.category),
                    );
                }
            }
            None => {
                by_key.insert(key, (item, score));
            }
        }
    }

    let mut merged: Vec<(SearchResultItem, i64)> = by_key.into_values().collect();
    merged.sort_by(|(a_item, a_score), (b_item, b_score)| {
        b_score
            .cmp(a_score)
            .then_with(|| a_item.title.chars().count().cmp(&b_item.title.chars().count()))
            .then_with(|| a_item.title.cmp(&b_item.title))
    });
    merged.truncate(limit);

    let hits = merged
        .into_iter()
        .map(|(item, score)| SearchHitDto { item, score })
        .collect();
    (hits, counts)
}

fn item_dedup_key(item: &SearchResultItem) -> String {
    if let Some(entry) = item.file_entry.as_ref() {
        normalize_match_key(&entry.path)
    } else {
        item.id.to_lowercase()
    }
}

fn decrement_category(counts: &mut CategoryCounts, category: Option<FileCategory>) {
    let Some(cat) = category else {
        return;
    };
    counts.all = counts.all.saturating_sub(1);
    match cat {
        FileCategory::All => {}
        FileCategory::App => counts.app = counts.app.saturating_sub(1),
        FileCategory::Document => counts.document = counts.document.saturating_sub(1),
        FileCategory::Image => counts.image = counts.image.saturating_sub(1),
        FileCategory::Video => counts.video = counts.video.saturating_sub(1),
        FileCategory::Audio => counts.audio = counts.audio.saturating_sub(1),
        FileCategory::Code => counts.code = counts.code.saturating_sub(1),
        FileCategory::Archive => counts.archive = counts.archive.saturating_sub(1),
        FileCategory::Folder => counts.folder = counts.folder.saturating_sub(1),
        FileCategory::Other => counts.other = counts.other.saturating_sub(1),
    }
}

fn split_roots_by_volume(roots: &[PathBuf]) -> Vec<(Option<String>, Vec<PathBuf>)> {
    let mut order: Vec<Option<String>> = Vec::new();
    let mut groups: HashMap<Option<String>, Vec<PathBuf>> = HashMap::new();

    for root in roots {
        let vol = if cfg!(windows) {
            extract_windows_drive_root(&root.to_string_lossy())
        } else {
            None
        };
        if !groups.contains_key(&vol) {
            order.push(vol.clone());
        }
        groups.entry(vol).or_default().push(root.clone());
    }

    order
        .into_iter()
        .filter_map(|key| groups.remove(&key).map(|roots| (key, roots)))
        .collect()
}

/// Validates a root path received in `IndexRequest::SetRoots`.
///
/// Rejects empty/whitespace strings, embedded NUL bytes, relative paths, UNC shares, and Win32
/// device/volume namespaces. On Windows, only standard `X:\...` / `X:/...` and extended local
/// drive paths `\\?\X:\...` / `\\?\X:/...` are accepted.
pub(crate) fn validate_index_root(raw: &str) -> std::result::Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("index root cannot contain NUL bytes".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("index root cannot be empty".to_owned());
    }

    #[cfg(windows)]
    {
        if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            let valid = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/');
            if !valid {
                return Err(format!(
                    "extended index root must be a local drive path (\\\\?\\X:\\...): {trimmed:?}"
                ));
            }
            return Ok(PathBuf::from(trimmed));
        }
        if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
            return Err(format!(
                "UNC and device namespace index roots are not allowed: {trimmed:?}"
            ));
        }
        let bytes = trimmed.as_bytes();
        let valid = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        if !valid {
            return Err(format!(
                "index root must be an absolute local drive path (X:\\...): {trimmed:?}"
            ));
        }
        Ok(PathBuf::from(trimmed))
    }

    #[cfg(not(windows))]
    {
        if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
            return Err(format!(
                "UNC and device namespace index roots are not allowed: {trimmed:?}"
            ));
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err(format!("index root must be an absolute path: {trimmed:?}"));
        }
        Ok(path)
    }
}

fn extract_windows_drive_root(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with(r"\\?\UNC\") {
        return None;
    }
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'))
    {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{letter}:\\"));
    }
    None
}

fn normalize_match_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    };
    let mut replaced = stripped.replace('\\', "/");
    let has_unc_prefix = replaced.starts_with("//");
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_slash = false;
    for (idx, ch) in replaced.char_indices() {
        if ch == '/' {
            if (idx < 2 && has_unc_prefix) || !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    replaced = collapsed;
    let is_drive_root = replaced.len() == 3
        && replaced.as_bytes()[1] == b':'
        && replaced.as_bytes()[2] == b'/';
    if replaced.len() > 1 && !is_drive_root {
        while replaced.ends_with('/') {
            replaced.pop();
        }
    }
    #[cfg(windows)]
    {
        replaced.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        replaced
    }
}

fn is_same_or_descendant(candidate_norm: &str, ancestor_norm: &str) -> bool {
    if candidate_norm == ancestor_norm {
        return true;
    }
    candidate_norm
        .strip_prefix(ancestor_norm)
        .is_some_and(|rest| ancestor_norm.ends_with('/') || rest.starts_with('/'))
}

fn dedup_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    if roots.len() <= 1 {
        return roots;
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(roots.len());
    for root in roots {
        let key = normalize_match_key(&root.to_string_lossy());
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        deduped.push(root);
    }
    deduped
}

fn now_unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_windows_drive_root_parses_standard_and_extended_paths() {
        assert_eq!(extract_windows_drive_root(r"d:\Docs"), Some("D:\\".into()));
        assert_eq!(extract_windows_drive_root(r"c:/Work/a"), Some("C:\\".into()));
        assert_eq!(extract_windows_drive_root(r"e:"), Some("E:\\".into()));
        assert_eq!(
            extract_windows_drive_root(r"\\?\F:\Projects"),
            Some("F:\\".into())
        );
        assert_eq!(extract_windows_drive_root(r"\\server\share"), None);
        assert_eq!(extract_windows_drive_root(r"\\?\UNC\server\share"), None);
        assert_eq!(extract_windows_drive_root("/tmp/docs"), None);
        assert_eq!(extract_windows_drive_root("relative"), None);
    }

    #[test]
    fn split_roots_groups_case_insensitively_by_volume() {
        let roots = vec![
            PathBuf::from(r"d:\Docs"),
            PathBuf::from(r"c:\Users"),
            PathBuf::from(r"D:\Projects"),
            PathBuf::from(r"\\server\share"),
        ];
        let groups = split_roots_by_volume(&roots);
        if cfg!(windows) {
            assert_eq!(groups.len(), 3);
            assert_eq!(groups[0].0.as_deref(), Some("D:\\"));
            assert_eq!(groups[0].1.len(), 2);
            assert_eq!(groups[1].0.as_deref(), Some("C:\\"));
            assert_eq!(groups[2].0, None);
        } else {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].0, None);
            assert_eq!(groups[0].1.len(), 4);
        }
    }

    #[test]
    fn merge_scored_hits_dedups_and_decrements_counts() {
        let entry = nianlai_ext_sdk::FileEntry {
            id: 1,
            name: "report.docx".into(),
            path: r"D:\Docs\report.docx".into(),
            parent_dir: r"D:\Docs".into(),
            extension: "docx".into(),
            category: FileCategory::Document,
            size_bytes: 100,
            modified_ts: 1,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        };
        let item_a = SearchResultItem {
            id: "file:1".into(),
            title: "report.docx".into(),
            subtitle: r"D:\Docs".into(),
            kind_label: "文档".into(),
            icon_key: None,
            file_entry: Some(entry.clone()),
            command_id: None,
            payload: None,
            score: 500,
            is_top_row: false,
            source_name: "index".into(),
        };
        let mut item_b = item_a.clone();
        item_b.id = "file:2".into();
        let mut c1 = CategoryCounts::default();
        c1.inc(FileCategory::Document);
        let mut c2 = CategoryCounts::default();
        c2.inc(FileCategory::Document);

        let (hits, merged_counts) =
            merge_scored_hits(vec![(item_a, 500)], c1, vec![(item_b, 900)], c2, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].score, 900);
        assert_eq!(merged_counts.all, 1);
        assert_eq!(merged_counts.document, 1);
    }

    #[test]
    fn e2e_connect_scan_pinyin_query_exclusion_pause_malformed_and_fallback_reconnect() {
        use std::io::Write;
        use std::time::Instant;

        use nianlai_ext_sdk::FileEntry;
        use nianlai_index::{ExclusionRule, ExclusionRuleKind, HybridIndexEngine, IndexMode};
        use tempfile::TempDir;

        static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);
        let pipe_name = format!(
            "nianlai.indexd.test.{}.{}",
            std::process::id(),
            PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
        );

        let tmp = TempDir::new().unwrap();
        let temp_root = tmp.path().to_path_buf();
        std::fs::write(temp_root.join("季度报告.docx"), b"report").unwrap();
        std::fs::write(temp_root.join("notes.txt"), b"notes").unwrap();
        std::fs::write(temp_root.join("temp.log"), b"log").unwrap();

        let fake_app = FileEntry {
            id: 0,
            name: "DemoApp.exe".into(),
            path: r"C:\Apps\DemoApp.exe".into(),
            parent_dir: r"C:\Apps".into(),
            extension: "exe".into(),
            category: FileCategory::App,
            size_bytes: 1024,
            modified_ts: 1_766_000_000,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        };

        // 2. Start IndexdServer on background thread with unique pipe name.
        let mut server = IndexdServer::bind(IndexdConfig {
            pipe_name: pipe_name.clone(),
            allowed_sid: None,
        })
        .unwrap()
        .without_usn()
        .start_background()
        .unwrap();

        // 2b. Verify a malformed frame closes only the bad client and leaves the server healthy
        // (run before HybridIndexEngine holds the single instance in non-elevated recycle mode).
        {
            let mut bad_client = PlatformIpcStream::connect(&pipe_name, 1_000).unwrap();
            bad_client.write_all(b"BAD!xxxxxx").unwrap();
            bad_client.flush().unwrap();
            let mut reply = [0u8; 16];
            let read_res = std::io::Read::read(&mut bad_client, &mut reply);
            assert!(matches!(read_res, Ok(0) | Err(_)));
        }
        std::thread::sleep(Duration::from_millis(30));

        // 3. Create HybridIndexEngine with short intervals.
        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
        };
        let engine = HybridIndexEngine::with_intervals(
            cfg.clone(),
            Some(pipe_name.clone()),
            Duration::from_millis(100),
            Duration::from_millis(150),
            Duration::from_millis(300),
        )
        .unwrap();

        // 4. Register StatusCallback and start scan + set local apps.
        let transitions = Arc::new(AtomicUsize::new(0));
        let transitions_cb = Arc::clone(&transitions);
        engine.set_status_callback(Arc::new(move || {
            transitions_cb.fetch_add(1, Ordering::AcqRel);
        }));
        engine.start_full_scan(vec![temp_root]);
        engine.set_apps(vec![fake_app]);

        // 5. Wait until ServiceConnected and file_count >= 3, with non-empty volume_statuses.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let stats = engine.stats();
            if stats.mode == IndexMode::ServiceConnected
                && stats.file_count >= 3
                && !engine.volume_statuses().is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let connected_stats = engine.stats();
        assert_eq!(connected_stats.mode, IndexMode::ServiceConnected);
        assert!(
            connected_stats.file_count >= 3,
            "expected >= 3 indexed files, got {}",
            connected_stats.file_count
        );
        assert!(
            !engine.volume_statuses().is_empty(),
            "expected non-empty volume_statuses"
        );
        assert_eq!(engine.service_version().as_deref(), Some(SERVICE_VERSION));

        // 6. Verify pinyin query finds 季度报告.docx and empty query includes fake_app.
        let mru = HashMap::new();
        let g1 = engine.next_query_gen();
        let (py_hits, _) = engine
            .search("jidubaogao", FileCategory::All, 20, &mru, g1)
            .unwrap();
        assert!(
            py_hits.iter().any(|h| h.title == "季度报告.docx"),
            "expected pinyin hit for 季度报告.docx, got {:?}",
            py_hits.iter().map(|h| &h.title).collect::<Vec<_>>()
        );

        let g2 = engine.next_query_gen();
        let (empty_hits, _) = engine
            .search("", FileCategory::All, 20, &mru, g2)
            .unwrap();
        assert!(
            empty_hits.iter().any(|h| h.title == "DemoApp.exe"),
            "expected empty query to include local fake_app, got {:?}",
            empty_hits.iter().map(|h| &h.title).collect::<Vec<_>>()
        );

        let g_log_before = engine.next_query_gen();
        let (log_before, _) = engine
            .search("temp.log", FileCategory::All, 20, &mru, g_log_before)
            .unwrap();
        assert!(
            log_before.iter().any(|h| h.title == "temp.log"),
            "expected temp.log before exclusion"
        );

        // 7. Apply exclusion rule removing .log files immediately.
        let mut tighter = cfg;
        tighter.rules.push(ExclusionRule {
            id: "exclude-log".into(),
            kind: ExclusionRuleKind::Extension,
            pattern: "log".into(),
            enabled: true,
            source_pack: None,
        });
        let diff = engine.apply_exclusion_config(tighter).unwrap();
        assert!(diff.has_additions);
        assert_eq!(diff.newly_excluded_count, 1);

        let g_log_after = engine.next_query_gen();
        let (log_after, _) = engine
            .search("temp.log", FileCategory::All, 20, &mru, g_log_after)
            .unwrap();
        assert!(
            log_after.is_empty(),
            "expected temp.log to be excluded immediately, got {:?}",
            log_after.iter().map(|h| &h.title).collect::<Vec<_>>()
        );

        // 8. Pause and resume round-trip.
        engine.set_paused(true);
        assert_eq!(engine.stats().mode, IndexMode::Paused);
        engine.set_paused(false);
        assert_eq!(engine.stats().mode, IndexMode::ServiceConnected);

        // 9. Confirm service still answers queries cleanly after the earlier malformed client.
        let g_after_bad = engine.next_query_gen();
        let (still_ok, _) = engine
            .search("notes.txt", FileCategory::All, 20, &mru, g_after_bad)
            .unwrap();
        assert!(
            still_ok.iter().any(|h| h.title == "notes.txt"),
            "server must remain healthy after malformed client frame"
        );

        // 10. Stop and drop server (releasing the Named Pipe handle) -> wait for FallbackDirIndex
        // and verify callback + fallback query.
        let transitions_before_stop = transitions.load(Ordering::Acquire);
        server.stop();
        drop(server);
        let fallback_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < fallback_deadline {
            let stats = engine.stats();
            if stats.mode == IndexMode::FallbackDirIndex
                && !stats.is_scanning
                && stats.file_count >= 2
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(engine.stats().mode, IndexMode::FallbackDirIndex);
        assert!(
            transitions.load(Ordering::Acquire) > transitions_before_stop,
            "expected StatusCallback to fire on disconnect/fallback"
        );
        let g_fb = engine.next_query_gen();
        let (fb_hits, _) = engine
            .search("jidubaogao", FileCategory::All, 20, &mru, g_fb)
            .unwrap();
        assert!(
            fb_hits.iter().any(|h| h.title == "季度报告.docx"),
            "expected fallback pinyin search to find 季度报告.docx"
        );

        // 11. Restart a new server on the same pipe name -> reconnects to ServiceConnected.
        let mut restarted = IndexdServer::bind(IndexdConfig {
            pipe_name,
            allowed_sid: None,
        })
        .unwrap()
        .without_usn()
        .start_background()
        .unwrap();
        let reconnect_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < reconnect_deadline {
            if engine.stats().mode == IndexMode::ServiceConnected {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(engine.stats().mode, IndexMode::ServiceConnected);

        // 12. Clean shutdown.
        engine.stop();
        restarted.stop();
    }

    #[test]
    fn validate_index_root_rejects_unc_device_and_relative_paths() {
        for bad in [
            "",
            "   ",
            "relative\\dir",
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\COM1",
            r"\\?\Volume{abc}\",
            "D:",
            "C:\0bad",
        ] {
            assert!(
                validate_index_root(bad).is_err(),
                "expected validate_index_root to reject {bad:?}"
            );
        }

        if cfg!(windows) {
            assert_eq!(validate_index_root(r"D:\").unwrap(), PathBuf::from(r"D:\"));
            assert_eq!(
                validate_index_root(r"D:\Work").unwrap(),
                PathBuf::from(r"D:\Work")
            );
            assert_eq!(
                validate_index_root(r"\\?\D:\Work").unwrap(),
                PathBuf::from(r"\\?\D:\Work")
            );
        }
    }

    #[test]
    fn query_with_usize_max_limit_is_clamped_safely() {
        static PIPE_SEQ: AtomicU64 = AtomicU64::new(100);
        let pipe_name = format!(
            "nianlai.indexd.limit.{}.{}",
            std::process::id(),
            PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let mut server = IndexdServer::bind(IndexdConfig {
            pipe_name: pipe_name.clone(),
            allowed_sid: None,
        })
        .unwrap()
        .start_background()
        .unwrap();

        let mut client = PlatformIpcStream::connect(&pipe_name, 1_000).unwrap();
        let req = IndexRequest::Query {
            request_id: 7,
            query: "notes".into(),
            category: FileCategory::All,
            limit: usize::MAX,
            mru_boost: Vec::new(),
        };
        write_frame(&mut client, &req).unwrap();
        let resp: IndexResponse = read_frame(&mut client).unwrap();
        assert!(matches!(
            resp,
            IndexResponse::QueryResult { request_id: 7, .. }
        ));

        // Also confirm SetRoots validation rejects UNC paths and oversized lists over IPC.
        write_frame(
            &mut client,
            &IndexRequest::SetRoots {
                roots: vec![r"\\server\share".into()],
            },
        )
        .unwrap();
        let err_resp: IndexResponse = read_frame(&mut client).unwrap();
        assert!(matches!(
            err_resp,
            IndexResponse::Error { ref code, .. } if code == "invalid_root"
        ));

        write_frame(
            &mut client,
            &IndexRequest::SetRoots {
                roots: (0..=MAX_ROOTS).map(|i| format!(r"C:\r{i}")).collect(),
            },
        )
        .unwrap();
        let too_many_roots: IndexResponse = read_frame(&mut client).unwrap();
        assert!(matches!(
            too_many_roots,
            IndexResponse::Error { ref code, .. } if code == "too_many_roots"
        ));

        drop(client);
        server.stop();
    }

    #[test]
    fn stop_during_active_rebuild_does_not_hang_or_restart_scan() {
        use std::time::Instant;
        use tempfile::TempDir;

        static PIPE_SEQ: AtomicU64 = AtomicU64::new(200);
        let pipe_name = format!(
            "nianlai.indexd.stop.{}.{}",
            std::process::id(),
            PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = TempDir::new().unwrap();
        for i in 0..50 {
            std::fs::write(tmp.path().join(format!("file_{i}.txt")), b"x").unwrap();
        }

        let mut server = IndexdServer::bind(IndexdConfig {
            pipe_name: pipe_name.clone(),
            allowed_sid: None,
        })
        .unwrap()
        .start_background()
        .unwrap();

        let mut client = PlatformIpcStream::connect(&pipe_name, 1_000).unwrap();
        write_frame(
            &mut client,
            &IndexRequest::SetRoots {
                roots: vec![tmp.path().to_string_lossy().into_owned()],
            },
        )
        .unwrap();
        let ack: IndexResponse = read_frame(&mut client).unwrap();
        assert_eq!(ack, IndexResponse::Ack);
        drop(client);

        let started = Instant::now();
        server.stop();
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "stop() took too long: {:?}",
            started.elapsed()
        );
        assert!(server.server.state.stop_flag.load(Ordering::Acquire));
        assert_eq!(
            server.server.state.active_rebuilds.load(Ordering::Acquire),
            0
        );
        assert!(!server.server.state.fallback_engine.stats().is_scanning);
    }

    #[test]
    fn idempotent_set_roots_and_exclusions_do_not_rebuild_and_status_matches() {
        use std::time::Instant;
        use nianlai_index::exclusion_config_to_dto;
        use tempfile::TempDir;

        static PIPE_SEQ: AtomicU64 = AtomicU64::new(300);
        let pipe_name = format!(
            "nianlai.indexd.idem.{}.{}",
            std::process::id(),
            PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("alpha.txt"), b"alpha").unwrap();
        std::fs::write(tmp.path().join("beta.txt"), b"beta").unwrap();
        let root = tmp.path().to_string_lossy().into_owned();

        let mut server = IndexdServer::bind(IndexdConfig {
            pipe_name: pipe_name.clone(),
            allowed_sid: None,
        })
        .unwrap()
        .without_usn()
        .start_background()
        .unwrap();

        let mut client = PlatformIpcStream::connect(&pipe_name, 1_000).unwrap();
        write_frame(
            &mut client,
            &IndexRequest::SetRoots {
                roots: vec![root.clone()],
            },
        )
        .unwrap();
        assert_eq!(read_frame::<_, IndexResponse>(&mut client).unwrap(), IndexResponse::Ack);

        let initial_status = {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                write_frame(&mut client, &IndexRequest::GetStatus).unwrap();
                match read_frame::<_, IndexResponse>(&mut client).unwrap() {
                    IndexResponse::Status(s) if !s.is_scanning && s.file_count >= 2 => break s,
                    _ if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    other => panic!("timed out waiting for initial scan, last={other:?}"),
                }
            }
        };
        let initial_rebuilds = server.server.state.rebuild_count.load(Ordering::Acquire);
        assert_eq!(initial_rebuilds, 1);

        let same_excl = exclusion_config_to_dto(&ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
        });

        // Re-sending identical SetRoots and SetExclusions twice must be complete no-ops.
        for _ in 0..2 {
            write_frame(
                &mut client,
                &IndexRequest::SetRoots {
                    roots: vec![root.clone()],
                },
            )
            .unwrap();
            assert_eq!(read_frame::<_, IndexResponse>(&mut client).unwrap(), IndexResponse::Ack);

            write_frame(
                &mut client,
                &IndexRequest::SetExclusions {
                    config: same_excl.clone(),
                },
            )
            .unwrap();
            assert_eq!(
                read_frame::<_, IndexResponse>(&mut client).unwrap(),
                IndexResponse::ExclusionsApplied(RuleDiffDto {
                    has_additions: false,
                    has_removals: false,
                    needs_full_rescan: false,
                    removed_dirs: Vec::new(),
                    newly_excluded_count: 0,
                })
            );
        }

        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            server.server.state.rebuild_count.load(Ordering::Acquire),
            initial_rebuilds,
            "idempotent SetRoots/SetExclusions must not trigger rebuild"
        );
        write_frame(&mut client, &IndexRequest::GetStatus).unwrap();
        let after_status = match read_frame::<_, IndexResponse>(&mut client).unwrap() {
            IndexResponse::Status(s) => s,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(after_status.file_count, initial_status.file_count);
        assert_eq!(after_status.dir_count, initial_status.dir_count);

        // Explicit TriggerRescan must still increment rebuild_count.
        write_frame(&mut client, &IndexRequest::TriggerRescan).unwrap();
        assert_eq!(read_frame::<_, IndexResponse>(&mut client).unwrap(), IndexResponse::Ack);
        let rescan_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < rescan_deadline {
            if server.server.state.rebuild_count.load(Ordering::Acquire) > initial_rebuilds {
                write_frame(&mut client, &IndexRequest::GetStatus).unwrap();
                if let IndexResponse::Status(s) = read_frame(&mut client).unwrap()
                    && !s.is_scanning
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            server.server.state.rebuild_count.load(Ordering::Acquire),
            initial_rebuilds + 1
        );

        drop(client);
        server.stop();
    }
}
