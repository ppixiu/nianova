//! Platform-neutral read-only IPC server and hybrid USN/fallback indexing engine for `nianova-indexd`.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use nianova_ext_sdk::{FileCategory, SearchResultItem};
use nianova_index::browse::{self, BrowseError, BrowseRequest, SearchRevision};
use nianova_index::ipc_conv::{
    browse_cursor_from_dto, browse_cursor_to_dto, ranking_context_from_dto, search_revision_to_dto,
};
use nianova_index::{
    BoundRoot, CategoryCounts, ExclusionConfig, ExclusionMatcher, FallbackIndexEngine, IndexStore,
    RootChangeOutcome, SearchEngine, UsnVolumeIndex, VolumeRegistry, category_counts_to_dto,
    exclusion_config_from_dto, plan_root_change, rule_diff_to_dto,
};
use nianova_ipc::protocol::{RecommendationDto, SearchContextDto};
#[cfg(test)]
use nianova_ipc::read_frame;
use nianova_ipc::{
    BoundRootDto, CategoryCountsDto, IndexModeDto, IndexRequest, IndexResponse, IndexStatusDto,
    IpcFrameError, PROTOCOL_VERSION, RuleDiffDto, SearchHitDto, VolumeBackendStatusDto,
    read_frame_idle_aware, write_frame,
};
use nianova_platform::{
    PlatformIpcListener, PlatformIpcStream, PlatformVolumes, USN_REASON_BASIC_INFO_CHANGE,
    USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_RENAME_NEW_NAME, UsnJournalCursor,
    UsnRecordEvent, UsnSnapshot, UsnUnavailableReason, UsnVolumeReader, UsnWaitOutcome,
    UsnWakeEvent, VolumeBackend, VolumeIdentity,
};
use parking_lot::{Mutex, RwLock};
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
/// (`HybridIndexEngine` backs off to 300s polling while idle, so healthy clients are kept open
/// up to `CLIENT_IDLE_TIMEOUT` across multiple 5s read slices.)
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Total inactivity budget before closing a connected client pipe (tolerates 300s idle polls).
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Continuous client/rebuild idle duration before the first working-set trim.
const IDLE_TRIM_AFTER: Duration = Duration::from_secs(15);
const IDLE_RETRIM_INTERVAL: Duration = Duration::from_secs(20);
const ACTIVE_USN_COALESCE: Duration = Duration::from_millis(300);
const IDLE_USN_COALESCE: Duration = Duration::from_secs(5);
const VOLUME_MONITOR_IDLE_INTERVAL: Duration = Duration::from_secs(15);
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
    // The existing test fixtures use a two-field literal and need no disk cache.
    #[cfg(not(test))]
    pub mmap_cache_dir: Option<PathBuf>,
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
    wake_event: Arc<UsnWakeEvent>,
    handle: Option<JoinHandle<()>>,
    usn_index: Arc<Mutex<UsnVolumeIndex>>,
}

impl UsnWorker {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.wake_event.signal();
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
    pending_groups: Mutex<Option<HashSet<Option<String>>>>,
    capture_cancel: Mutex<Arc<AtomicBool>>,
    query_gen: AtomicU64,
    view_gen: AtomicU64,
    active_rebuilds: Arc<AtomicUsize>,
    rebuild_lock: Mutex<()>,
    lifecycle_lock: Mutex<()>,
    volume_transition: Mutex<()>,
    bound_roots: Mutex<Option<VolumeRegistry>>,
    authorized_mounts: RwLock<HashSet<PathBuf>>,
    volumes_backend: Arc<dyn VolumeBackend>,
    rebuild_threads: Mutex<Vec<JoinHandle<()>>>,
    usn_store: Arc<RwLock<IndexStore>>,
    usn_file_count: AtomicUsize,
    usn_dir_count: AtomicUsize,
    usn_last_updated_ts: AtomicI64,
    #[cfg(test)]
    rebuild_count: AtomicUsize,
    #[cfg(test)]
    rebuild_gate: Mutex<Option<RebuildGate>>,
    usn_workers: Mutex<HashMap<String, UsnWorker>>,
    usn_recovery_attempts: Mutex<HashMap<String, u8>>,
    app_catalog_paths: RwLock<HashSet<String>>,
    volumes: RwLock<VolumeLayout>,
    fallback_engine: FallbackIndexEngine,
    search_engine: SearchEngine,
    started_at: Instant,
    // Updated by client interactions and rebuilds, independent of journal traffic.
    last_activity_ms: AtomicU64,
    idle_trim_lock: Mutex<()>,
    idle_trimmed: AtomicBool,
    usn_dirty_since_trim: AtomicBool,
    last_trim_ms: AtomicU64,
}

impl IndexdState {
    #[cfg(test)]
    fn new() -> Result<Self> {
        Self::with_mmap_cache_dir(None)
    }

    fn with_mmap_cache_dir(mmap_cache_dir: Option<PathBuf>) -> Result<Self> {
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
        if let Some(dir) = mmap_cache_dir {
            fallback_engine.set_mmap_dir(dir);
        }
        Ok(Self {
            exclusion: RwLock::new((default_config, matcher)),
            roots: RwLock::new(Vec::new()),
            paused: AtomicBool::new(false),
            pending_rebuild: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            rebuild_gen: AtomicU64::new(0),
            pending_groups: Mutex::new(Some(HashSet::new())),
            capture_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
            query_gen: AtomicU64::new(0),
            view_gen: AtomicU64::new(0),
            active_rebuilds: Arc::new(AtomicUsize::new(0)),
            rebuild_lock: Mutex::new(()),
            lifecycle_lock: Mutex::new(()),
            volume_transition: Mutex::new(()),
            bound_roots: Mutex::new(None),
            authorized_mounts: RwLock::new(HashSet::new()),
            volumes_backend: Arc::new(PlatformVolumes),
            rebuild_threads: Mutex::new(Vec::new()),
            usn_store: Arc::new(RwLock::new(IndexStore::new_compact_usn())),
            usn_file_count: AtomicUsize::new(0),
            usn_dir_count: AtomicUsize::new(0),
            usn_last_updated_ts: AtomicI64::new(0),
            #[cfg(test)]
            rebuild_count: AtomicUsize::new(0),
            #[cfg(test)]
            rebuild_gate: Mutex::new(None),
            usn_workers: Mutex::new(HashMap::new()),
            usn_recovery_attempts: Mutex::new(HashMap::new()),
            app_catalog_paths: RwLock::new(HashSet::new()),
            volumes: RwLock::new(VolumeLayout::default()),
            fallback_engine,
            search_engine: SearchEngine::new(),
            started_at: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            idle_trim_lock: Mutex::new(()),
            idle_trimmed: AtomicBool::new(false),
            usn_dirty_since_trim: AtomicBool::new(false),
            last_trim_ms: AtomicU64::new(0),
        })
    }

    fn note_activity(&self) {
        let wake_workers = {
            let _trim = self.idle_trim_lock.lock();
            let now_ms = self.elapsed_ms();
            let last_ms = self.last_activity_ms.swap(now_ms, Ordering::AcqRel);
            let was_trimmed = self.idle_trimmed.swap(false, Ordering::AcqRel);
            was_trimmed || Duration::from_millis(now_ms.saturating_sub(last_ms)) >= IDLE_TRIM_AFTER
        };
        if wake_workers {
            self.wake_usn_workers();
        }
    }

    fn maybe_trim_working_set_if_idle(&self) -> bool {
        if self.next_idle_trim_delay() != Some(Duration::ZERO) {
            return false;
        }
        // A batch holds lifecycle_lock through prefiltering and applying events.
        // Try-lock so a worker can still exit if a lifecycle transition is joining it.
        let Some(_life) = self.lifecycle_lock.try_lock() else {
            return false;
        };
        let _trim = self.idle_trim_lock.lock();
        if self.next_idle_trim_delay() != Some(Duration::ZERO)
            || self.idle_duration() < IDLE_TRIM_AFTER
            || self.stop_flag.load(Ordering::Acquire)
            || self.is_scanning_for_idle_trim()
        {
            return false;
        }

        self.fallback_engine.release_idle_memory();
        self.search_engine.clear_refinement_cache();
        nianova_platform::trim_current_process_working_set();
        self.last_trim_ms
            .store(self.elapsed_ms(), Ordering::Release);
        self.usn_dirty_since_trim.store(false, Ordering::Release);
        self.idle_trimmed.store(true, Ordering::Release);
        true
    }

    fn next_idle_trim_delay(&self) -> Option<Duration> {
        if !self.idle_trimmed.load(Ordering::Acquire) {
            Some(IDLE_TRIM_AFTER.saturating_sub(self.idle_duration()))
        } else if self.usn_dirty_since_trim.load(Ordering::Acquire) {
            let last_ms = self.last_trim_ms.load(Ordering::Acquire);
            let since_trim = Duration::from_millis(self.elapsed_ms().saturating_sub(last_ms));
            Some(IDLE_RETRIM_INTERVAL.saturating_sub(since_trim))
        } else {
            None
        }
    }

    fn usn_wait_timeout(&self) -> Option<Duration> {
        self.next_idle_trim_delay().map(|delay| {
            // A due trim that was blocked by a rebuild or transition needs a retry.
            if delay.is_zero() {
                Duration::from_secs(1)
            } else {
                delay
            }
        })
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    fn idle_duration(&self) -> Duration {
        let last_ms = self.last_activity_ms.load(Ordering::Acquire);
        Duration::from_millis(self.elapsed_ms().saturating_sub(last_ms))
    }

    fn is_scanning_for_idle_trim(&self) -> bool {
        self.active_rebuilds.load(Ordering::Acquire) > 0 || self.fallback_engine.stats().is_scanning
    }

    fn capture_ntfs_snapshot(
        &self,
        volume_root: &str,
        generation: u64,
    ) -> std::result::Result<UsnSnapshot, UsnUnavailableReason> {
        let cancelled = self.capture_cancel.lock().clone();
        if !self.rebuild_is_current(generation) || cancelled.load(Ordering::Acquire) {
            return Err(UsnUnavailableReason::Io("cancelled".into()));
        }
        // Unit tests must never enumerate the host MFT, even on elevated CI runners.
        #[cfg(test)]
        {
            let _ = volume_root;
            Err(UsnUnavailableReason::AccessDenied)
        }
        #[cfg(not(test))]
        nianova_platform::snapshot_ntfs_volume(volume_root, Some(&cancelled))
    }

    /// Captures an MFT/USN snapshot, auto-initializing the USN journal on a local fixed
    /// NTFS volume when `JournalNotActive` is reported, and returns a UI-ready reason string.
    fn capture_ntfs_snapshot_auto(
        &self,
        volume_root: &str,
        generation: u64,
    ) -> std::result::Result<UsnSnapshot, String> {
        match self.capture_ntfs_snapshot(volume_root, generation) {
            Ok(snapshot) => Ok(snapshot),
            Err(reason) => {
                if !matches!(reason, UsnUnavailableReason::JournalNotActive)
                    || !self.rebuild_is_current(generation)
                {
                    return Err(describe_usn_unavailable(&reason));
                }
                if !self.is_local_fixed_ntfs(volume_root) {
                    warn!(
                        volume = %volume_root,
                        "NTFS 变更日志未启用且卷非本地固定 NTFS，跳过自动创建并降级目录索引"
                    );
                    return Err(describe_usn_unavailable(&reason));
                }
                info!(
                    volume = %volume_root,
                    "NTFS 变更日志未启用，尝试自动创建 USN 日志"
                );
                match nianova_platform::ensure_ntfs_usn_journal(volume_root) {
                    Ok(()) => {
                        info!(
                            volume = %volume_root,
                            "USN 日志自动初始化成功，重试 MFT 快照枚举"
                        );
                        self.capture_ntfs_snapshot(volume_root, generation)
                            .map_err(|retry_err| describe_usn_unavailable(&retry_err))
                    }
                    Err(create_err) => {
                        let msg = format!(
                            "NTFS 变更日志未启用且无法自动创建（{}）",
                            describe_usn_unavailable(&create_err)
                        );
                        warn!(volume = %volume_root, reason = %msg, "自动创建 USN 日志失败");
                        Err(msg)
                    }
                }
            }
        }
    }

    /// True when `volume_root` belongs to a local fixed (non-removable, non-network) NTFS volume.
    fn is_local_fixed_ntfs(&self, volume_root: &str) -> bool {
        if extract_windows_drive_root(volume_root).is_none() {
            return false;
        }
        let Ok(volumes) = self.volumes_backend.volumes() else {
            return false;
        };
        let path = PathBuf::from(volume_root);
        let matched = nianova_platform::bind_root(&path, &volumes)
            .and_then(|(identity, _)| volumes.iter().find(|v| v.identity == identity))
            .or_else(|| {
                let drive = extract_windows_drive_root(volume_root)?;
                volumes.iter().find(|v| {
                    v.mount_paths.iter().any(|m| {
                        extract_windows_drive_root(&m.to_string_lossy()).as_deref()
                            == Some(drive.as_str())
                    })
                })
            });
        matched.is_some_and(|v| {
            !v.is_removable && v.fs_name.eq_ignore_ascii_case("NTFS") && v.supports_usn
        })
    }

    fn cancel_queries(&self) -> u64 {
        self.query_gen.fetch_add(1, Ordering::AcqRel);
        self.fallback_engine.next_query_gen()
    }

    fn rebuild_is_current(&self, generation: u64) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            && !self.paused.load(Ordering::Acquire)
            && self.rebuild_gen.load(Ordering::Acquire) == generation
    }

    // Call under lifecycle_lock. A paused request invalidates the current build
    // immediately and leaves exactly one rebuild pending for resume.
    fn request_rebuild(self: &Arc<Self>) {
        *self.pending_groups.lock() = None;
        self.schedule_rebuild();
    }

    fn schedule_rebuild(self: &Arc<Self>) {
        let generation = self.rebuild_gen.fetch_add(1, Ordering::AcqRel) + 1;
        // Abort an obsolete ioctl enumeration at its next batch boundary.
        let mut token = self.capture_cancel.lock();
        token.store(true, Ordering::Release);
        *token = Arc::new(AtomicBool::new(false));
        drop(token);
        let paused = self.paused.load(Ordering::Acquire);
        self.pending_rebuild.store(paused, Ordering::Release);
        if !paused && !self.stop_flag.load(Ordering::Acquire) && !self.roots.read().is_empty() {
            self.spawn_full_rebuild_with_gen(generation);
        }
    }

    fn store_usn_counts(&self, files: usize, dirs: usize) {
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        self.usn_file_count.store(files, Ordering::Release);
        self.usn_dir_count.store(dirs, Ordering::Release);
    }

    fn handle_request(self: &Arc<Self>, req: IndexRequest) -> IndexResponse {
        if !matches!(req, IndexRequest::Ping | IndexRequest::GetStatus) {
            self.note_activity();
        }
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
                let _bound_change = self.volume_transition.lock();
                *self.bound_roots.lock() = None;
                self.apply_roots(dedup_roots(validated));
                IndexResponse::Ack
            }
            IndexRequest::SetBoundRoots { roots } => {
                if roots.len() > MAX_ROOTS {
                    return IndexResponse::Error {
                        code: "too_many_roots".into(),
                        message: format!("at most {MAX_ROOTS} roots"),
                    };
                }
                let authorized = roots
                    .iter()
                    .filter_map(|root| root.resolved_path.as_deref())
                    .map(validate_index_root)
                    .collect::<std::result::Result<HashSet<_>, _>>();
                let parsed: std::result::Result<Vec<_>, _> =
                    roots.into_iter().map(parse_bound_root).collect();
                match (parsed, authorized) {
                    (Ok(roots), Ok(authorized)) => {
                        let _transition = self.volume_transition.lock();
                        *self.authorized_mounts.write() = authorized;
                        self.bound_roots
                            .lock()
                            .get_or_insert_with(VolumeRegistry::default)
                            .replace(roots);
                        self.reconcile_volumes();
                        IndexResponse::Ack
                    }
                    (Err(message), _) | (_, Err(message)) => IndexResponse::Error {
                        code: "invalid_root_binding".into(),
                        message,
                    },
                }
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
                if paused {
                    self.fallback_engine.set_paused(true);
                    self.wake_usn_workers();
                    if !prev && self.active_rebuilds.load(Ordering::Acquire) > 0 {
                        self.schedule_rebuild();
                    }
                } else if prev {
                    if self.pending_rebuild.swap(false, Ordering::AcqRel) {
                        self.fallback_engine.set_paused(false);
                        self.schedule_rebuild();
                        self.wake_usn_workers();
                    } else {
                        self.fallback_engine.set_paused(false);
                        self.wake_usn_workers();
                    }
                }
                IndexResponse::Ack
            }
            IndexRequest::TriggerRescan => {
                let _life = self.lifecycle_lock.lock();
                self.request_rebuild();
                IndexResponse::Ack
            }
            IndexRequest::SetAppCatalogPaths { paths } => {
                if !valid_app_paths(&paths) {
                    return IndexResponse::Error {
                        code: "invalid_app_catalog_paths".to_owned(),
                        message: "invalid app catalog paths".to_owned(),
                    };
                }
                let normalized: HashSet<String> =
                    paths.iter().map(|p| normalize_match_key(p)).collect();
                *self.app_catalog_paths.write() = normalized;
                self.view_gen.fetch_add(1, Ordering::AcqRel);
                IndexResponse::Ack
            }
            IndexRequest::RankedQuery {
                request_id,
                query,
                category,
                limit,
                context,
            } => {
                if !valid_search_context(&context) || query.len() > 32_768 {
                    return query_error("invalid_ranked_query");
                }
                let paths = self.app_catalog_paths.read();
                let context = ranking_context_from_dto(context);
                let limit = limit.min(MAX_QUERY_LIMIT);
                self.with_query_stores(|stores, generation, _rev| {
                    let mut counts = CategoryCounts::default();
                    let mut hits = Vec::new();
                    for store in stores {
                        let Some((rows, tally)) = self.search_engine.search_ranked_with_scores(
                            store,
                            &query,
                            category,
                            limit,
                            &context,
                            &paths,
                            &self.query_gen,
                            generation,
                        ) else {
                            return query_error("cancelled");
                        };
                        counts.merge(tally);
                        hits.extend(
                            rows.into_iter()
                                .map(|(item, score)| SearchHitDto { item, score }),
                        );
                    }
                    hits.sort_by_cached_key(|hit| {
                        (std::cmp::Reverse(hit.score), item_dedup_key(&hit.item))
                    });
                    hits.truncate(limit);
                    IndexResponse::QueryResult {
                        request_id,
                        hits,
                        counts: category_counts_to_dto(counts),
                    }
                })
            }
            IndexRequest::RankedPage {
                request_id,
                session_id,
                query,
                category,
                page_size,
                cursor,
                context,
            } => {
                use nianova_index::ranked_page::*;
                if !valid_search_context(&context) {
                    return query_error("invalid_ranked_page");
                }
                let paths = self.app_catalog_paths.read();
                self.with_query_stores(|stores, generation, view| {
                    let revision = RankedPageRevision {
                        client: view,
                        service: None,
                    };
                    let request = RankedPageRequest {
                        query,
                        category,
                        page_size,
                        session_id,
                        context: Arc::new(ranking_context_from_dto(context)),
                        cursor: cursor.map(|cursor| RankedPageCursor {
                            query: cursor.query,
                            category: cursor.category,
                            session_id: cursor.session_id,
                            revision: RankedPageRevision {
                                client: nianova_index::ipc_conv::search_revision_from_dto(
                                    cursor.revision,
                                ),
                                service: None,
                            },
                            last_score: cursor.last_score,
                            last_key: cursor.last_key,
                        }),
                    };
                    if let Err(error) = validate_ranked_page(&request, revision) {
                        return query_error(if matches!(error, BrowseError::CursorInvalid) {
                            "cursor_invalid"
                        } else {
                            "invalid_ranked_page"
                        });
                    }
                    let mut candidates = Vec::with_capacity(stores.len());
                    for store in stores {
                        let Some(page) = self.search_engine.search_ranked_page_in_store(
                            store,
                            &request,
                            &paths,
                            &self.query_gen,
                            generation,
                        ) else {
                            return query_error("cancelled");
                        };
                        candidates.push(page);
                    }
                    let page = merge_ranked_candidates(candidates, page_size);
                    IndexResponse::RankedPage {
                        request_id,
                        hits: page
                            .items
                            .into_iter()
                            .map(|item| SearchHitDto {
                                score: item.score,
                                item,
                            })
                            .collect(),
                        counts: category_counts_to_dto(page.counts),
                        has_more: page.has_more,
                        revision: search_revision_to_dto(view),
                    }
                })
            }
            IndexRequest::QuickRecommendations { category, context } => {
                if !valid_search_context(&context) {
                    return query_error("invalid_recommendations");
                }
                let paths = self.app_catalog_paths.read();
                let context = ranking_context_from_dto(context);
                self.with_query_stores(|stores, generation, _rev| {
                    browse::recommendation_candidates(stores, category, &context, &paths, &|| {
                        self.query_gen.load(Ordering::Acquire) != generation
                    })
                    .map_or_else(
                        || query_error("cancelled"),
                        |rows| {
                            IndexResponse::Recommendations(
                                rows.into_iter()
                                    .map(|(group, item)| RecommendationDto {
                                        group: group as u8,
                                        item,
                                    })
                                    .collect(),
                            )
                        },
                    )
                })
            }
            IndexRequest::Browse {
                category,
                page_size,
                cursor,
            } => {
                if cursor.as_ref().is_some_and(|c| {
                    c.last_path_key.contains('\0') || c.last_path_key.len() > 32_768
                }) {
                    return query_error("invalid_browse_request");
                }
                let req = BrowseRequest {
                    category,
                    page_size,
                    cursor: cursor.map(browse_cursor_from_dto),
                };
                let app_paths = self.app_catalog_paths.read();
                self.with_query_stores(|stores, generation, revision| {
                    match browse::browse_stores_filtered(
                        stores,
                        &req,
                        revision,
                        &app_paths,
                        &|| self.query_gen.load(Ordering::Acquire) != generation,
                    ) {
                        Ok(page) => IndexResponse::BrowsePage {
                            items: page.items,
                            counts: category_counts_to_dto(page.counts),
                            next: page.next_cursor.map(browse_cursor_to_dto),
                            revision: search_revision_to_dto(page.revision),
                        },
                        Err(BrowseError::CursorInvalid) => query_error("cursor_invalid"),
                        Err(BrowseError::Cancelled) => query_error("cancelled"),
                        Err(BrowseError::Unavailable(_)) => query_error("invalid_browse_request"),
                    }
                })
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

    // The volume transition lock serializes this poll with SetBoundRoots and SetRoots.
    fn reconcile_volumes(self: &Arc<Self>) {
        if self.bound_roots.lock().is_none() || self.stop_flag.load(Ordering::Acquire) {
            return;
        }
        let observed = match self.volumes_backend.volumes() {
            Ok(volumes) => volumes,
            Err(err) => {
                debug!(%err, "volume probe failed");
                return;
            }
        };
        let delta = self
            .bound_roots
            .lock()
            .as_mut()
            .map(|registry| registry.reconcile(&observed));
        if let Some(delta) = delta {
            let mounts = self.authorized_mounts.read();
            let roots: Vec<_> = delta
                .online_roots
                .into_iter()
                .filter(|path| mounts.contains(path))
                .collect();
            drop(mounts);
            if !delta.replaced_roots.is_empty() {
                let retained = roots
                    .iter()
                    .filter(|path| {
                        let path = normalize_match_key(&path.to_string_lossy());
                        !delta.replaced_roots.iter().any(|root| {
                            let root = normalize_match_key(&root.to_string_lossy());
                            is_same_or_descendant(&path, &root)
                                || is_same_or_descendant(&root, &path)
                        })
                    })
                    .cloned()
                    .collect();
                self.apply_roots(retained);
            }
            self.apply_roots(roots);
        }
    }

    fn apply_roots(self: &Arc<Self>, roots: Vec<PathBuf>) -> RootChangeOutcome {
        let _life = self.lifecycle_lock.lock();
        let old = self.roots.read().clone();
        let delta = plan_root_change(&old, &roots);
        if !delta.changed {
            return RootChangeOutcome {
                pending: self.pending_rebuild.load(Ordering::Acquire),
                ..Default::default()
            };
        }
        let roots = delta.roots;
        let old_groups: HashMap<_, _> = split_roots_by_volume(&old).into_iter().collect();
        let groups: HashMap<_, _> = split_roots_by_volume(&roots).into_iter().collect();
        *self.roots.write() = roots.clone();
        self.cancel_queries();
        let mut pending = self.pending_groups.lock();
        if let Some(pending) = pending.as_mut() {
            pending.retain(|key| groups.contains_key(key));
        }
        let mut layout = self.volumes.write();
        let stopped: Vec<_> = layout
            .usn_volumes
            .keys()
            .filter(|key| !groups.contains_key(&Some((*key).clone())))
            .cloned()
            .collect();
        // Removed pollers hold a stop token and can finish without holding this lock.
        for key in stopped {
            if let Some(worker) = self.usn_workers.lock().remove(&key) {
                worker.signal_stop();
                if let Some(handle) = worker.handle {
                    self.push_rebuild_handle(handle);
                }
            }
            layout.usn_volumes.remove(&key);
        }
        let old_fallback: HashSet<_> = split_roots_by_volume(&layout.fallback_roots)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let mut fallback = Vec::new();
        for (key, new) in &groups {
            if old_fallback.contains(key) {
                fallback.extend(new.iter().cloned());
                continue;
            }
            let old = old_groups.get(key).map_or(&[][..], Vec::as_slice);
            let existing = key.as_ref().and_then(|key| layout.usn_volumes.get_mut(key));
            let needs_scan = existing.is_none() || !plan_root_change(old, new).scan.is_empty();
            if let Some(existing) = existing {
                *existing = new.clone();
            }
            if needs_scan && let Some(pending) = pending.as_mut() {
                pending.insert(key.clone());
            }
        }
        layout.fallback_roots = dedup_roots(fallback);
        if roots.is_empty() {
            *pending = Some(HashSet::new());
            layout.statuses.clear();
        } else {
            layout.statuses.retain(|status| {
                let path = status_sort_key(status);
                groups.contains_key(&extract_windows_drive_root(path))
            });
        }
        let fallback = layout.fallback_roots.clone();
        let usn_roots = layout
            .usn_volumes
            .values()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        drop(layout);
        self.fallback_engine.apply_roots(fallback);
        let usn_indexes = self.active_usn_indices();
        {
            let mut store = self.usn_store.write();
            store.retain_roots_no_compact(&usn_roots);
            store.prune_no_compact(&self.exclusion.read().1);
            self.store_usn_counts(store.file_count(), store.dir_count());
            if let Some(remap) = store.maybe_compact_with_remap() {
                Self::remap_usn_indices_locked(&store, &usn_indexes, &remap);
            } else {
                Self::sweep_usn_indices_locked(&store, &usn_indexes);
            }
        }
        let scheduled = pending.as_ref().map_or(groups.len(), HashSet::len);
        drop(pending);
        if scheduled > 0 || self.active_rebuilds.load(Ordering::Acquire) > 0 {
            self.schedule_rebuild();
        }
        let paused = self.paused.load(Ordering::Acquire);
        RootChangeOutcome {
            changed: true,
            scheduled_regions: if paused { 0 } else { scheduled },
            pending: paused && scheduled > 0,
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

        let life = self.lifecycle_lock.lock();
        let mut stopped = Vec::new();
        let (diff, rebuild, affected) = {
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
            self.cancel_queries();
            let diff = excl_guard.0.diff(&next);
            let backend_changed =
                excl_guard.0.max_file_size_bytes.is_some() != next.max_file_size_bytes.is_some();
            excl_guard.0 = next.clone();
            excl_guard.1 = Arc::clone(&new_matcher);

            let mut total_pruned = 0usize;
            // USN_RECORD_V2 omits file length. Never trust its placeholder zero
            // when a size limit is enabled, including while indexing is paused.
            if backend_changed && next.max_file_size_bytes.is_some() {
                stopped = self.take_and_signal_all_usn_workers();
                let mut layout = self.volumes.write();
                layout.usn_volumes.clear();
                layout
                    .statuses
                    .retain(|status| matches!(status, VolumeBackendStatusDto::DirFallback { .. }));
                let mut store = self.usn_store.write();
                total_pruned += store.len();
                *store = IndexStore::new_compact_usn();
                self.store_usn_counts(0, 0);
                self.usn_last_updated_ts.store(0, Ordering::Release);
            } else if diff.has_additions {
                let usn_indexes = self.active_usn_indices();
                let (pruned, fc, dc) = {
                    let mut store = self.usn_store.write();
                    let pruned = store.prune_no_compact(&new_matcher);
                    if let Some(remap) = store.maybe_compact_with_remap() {
                        Self::remap_usn_indices_locked(&store, &usn_indexes, &remap);
                    } else {
                        Self::sweep_usn_indices_locked(&store, &usn_indexes);
                    }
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

            let rebuild = backend_changed || self.active_rebuilds.load(Ordering::Acquire) > 0;
            let affected = if !rebuild && (diff.needs_full_rescan || !diff.removed_dirs.is_empty())
            {
                self.affected_usn_volumes(&diff)
            } else {
                Vec::new()
            };
            (diff, rebuild, affected)
        };

        if rebuild || (!affected.is_empty() && self.paused.load(Ordering::Acquire)) {
            self.request_rebuild();
        } else if !affected.is_empty() && !self.stop_flag.load(Ordering::Acquire) {
            self.spawn_usn_volume_rebuild(affected, self.rebuild_gen.load(Ordering::Acquire));
        }
        drop(life);
        for mut worker in stopped {
            worker.join();
        }

        IndexResponse::ExclusionsApplied(rule_diff_to_dto(&diff))
    }

    fn affected_usn_volumes(&self, diff: &nianova_index::RuleDiff) -> Vec<String> {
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
        let last_updated_ts =
            self.usn_last_updated_ts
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

        let roots = self.bound_roots.lock();
        IndexStatusDto {
            mode,
            file_count,
            dir_count,
            last_updated_ts,
            is_paused,
            is_scanning,
            volumes,
            service_version: SERVICE_VERSION.to_owned(),
            offline_roots: roots.as_ref().map_or(0, VolumeRegistry::offline_count),
            volume_epoch: roots.as_ref().map_or(0, VolumeRegistry::epoch),
        }
    }

    fn with_query_stores(
        &self,
        f: impl FnOnce(&[&IndexStore], u64, SearchRevision) -> IndexResponse,
    ) -> IndexResponse {
        let (uses_usn, uses_fallback, generation) = {
            let _life = self.lifecycle_lock.lock();
            if self.stop_flag.load(Ordering::Acquire) {
                return query_error("cancelled");
            }
            self.cancel_queries();
            let layout = self.volumes.read();
            (
                !layout.usn_volumes.is_empty(),
                !layout.fallback_roots.is_empty(),
                self.query_gen.load(Ordering::Acquire),
            )
        };
        let usn = self.usn_store.read();
        self.fallback_engine.with_store(|fallback| {
            let mut stores: Vec<&IndexStore> = Vec::with_capacity(2);
            if uses_usn {
                stores.push(&usn);
            }
            if uses_fallback {
                stores.push(fallback);
            }
            let revision = SearchRevision {
                files: self.view_gen.load(Ordering::Acquire),
                config: self.fallback_engine.data_revision(),
                ..Default::default()
            };
            if self.query_gen.load(Ordering::Acquire) != generation {
                return query_error("cancelled");
            }
            let response = f(&stores, generation, revision);
            if self.query_gen.load(Ordering::Acquire) != generation {
                return query_error("cancelled");
            }
            response
        })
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

        let (has_usn, has_fb, generation, fb_gen) = {
            let _life = self.lifecycle_lock.lock();
            if self.stop_flag.load(Ordering::Acquire) {
                return (Vec::new(), CategoryCountsDto::default());
            }
            let fb_gen = self.cancel_queries();
            let layout = self.volumes.read();
            (
                !layout.usn_volumes.is_empty(),
                !layout.fallback_roots.is_empty(),
                self.query_gen.load(Ordering::Acquire),
                fb_gen,
            )
        };
        if !has_usn && !has_fb {
            return (Vec::new(), CategoryCountsDto::default());
        }

        let mru_map: HashMap<String, i64> = mru_boost.into_iter().collect();

        if !has_usn {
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

        let (usn_items, usn_counts) = {
            let store = self.usn_store.read();
            self.search_engine
                .search_with_scores(
                    &store,
                    query,
                    category,
                    limit,
                    &mru_map,
                    &self.query_gen,
                    generation,
                )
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

        let (fb_items, fb_counts) = self
            .fallback_engine
            .search_with_scores(query, category, limit, &mru_map, fb_gen)
            .unwrap_or_default();

        if self.query_gen.load(Ordering::Acquire) != generation {
            return (Vec::new(), CategoryCountsDto::default());
        }
        let (hits, counts) = merge_scored_hits(usn_items, usn_counts, fb_items, fb_counts, limit);
        (hits, category_counts_to_dto(counts))
    }

    fn spawn_full_rebuild_with_gen(self: &Arc<Self>, my_gen: u64) {
        self.active_rebuilds.fetch_add(1, Ordering::AcqRel);
        let state = Arc::clone(self);
        let spawn_res = std::thread::Builder::new()
            .name("nianova-indexd-rebuild".into())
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
        self.note_activity();
        #[cfg(test)]
        self.rebuild_count.fetch_add(1, Ordering::AcqRel);

        #[cfg(test)]
        if let Some(gate) = self.rebuild_gate.lock().take() {
            gate.block();
        }
        let roots = self.roots.read().clone();
        let groups = split_roots_by_volume(&roots);
        let (needs_size, matcher) = {
            let config = self.exclusion.read();
            (
                config.0.max_file_size_bytes.is_some(),
                Arc::clone(&config.1),
            )
        };
        let selected = self.pending_groups.lock().clone();
        let todo: Vec<(Option<String>, Vec<PathBuf>)> = groups
            .into_iter()
            .filter(|(key, _)| selected.as_ref().is_none_or(|s| s.contains(key)))
            .collect();

        if selected.is_none() {
            // Full rebuild of every group: construct fresh_store entirely off-lock, then swap atomically.
            let mut fresh_store = IndexStore::new_compact_usn();
            let mut usn_built: Vec<(String, Vec<PathBuf>, UsnVolumeIndex, UsnJournalCursor)> =
                Vec::new();
            let mut fallback_statuses = Vec::new();
            let mut fallback_roots_add = Vec::new();

            for (key, vol_roots) in &todo {
                if !self.rebuild_is_current(my_gen) {
                    return;
                }
                let snapshot = match &key {
                    Some(volume) if !needs_size => self.capture_ntfs_snapshot_auto(volume, my_gen),
                    _ => Err(if needs_size {
                        "file size limit requires directory metadata (文件大小上限规则需要目录元数据)".to_owned()
                    } else {
                        "unsupported volume path for NTFS USN (路径不支持 NTFS USN，降级目录索引)"
                            .to_owned()
                    }),
                };
                if !self.rebuild_is_current(my_gen) {
                    return;
                }
                match (key, snapshot) {
                    (Some(volume), Ok(snapshot)) => {
                        let cursor = snapshot.cursor.clone();
                        let index = UsnVolumeIndex::from_snapshot(
                            snapshot,
                            vol_roots,
                            &matcher,
                            &mut fresh_store,
                        );
                        usn_built.push((volume.clone(), vol_roots.clone(), index, cursor));
                    }
                    (key, snapshot) => {
                        let reason = snapshot
                            .err()
                            .unwrap_or_else(|| "unsupported volume".into());
                        push_group_fallback_statuses(
                            &mut fallback_statuses,
                            key,
                            vol_roots,
                            &reason,
                        );
                        fallback_roots_add.extend(vol_roots.iter().cloned());
                    }
                }
            }
            for (_, vol_roots) in &todo {
                for root in vol_roots {
                    fresh_store.add_explicit_root(root);
                }
            }
            if let Some(remap) = fresh_store.maybe_compact_with_remap() {
                for (_, _, index, _) in &mut usn_built {
                    index.remap_store_indices(&remap);
                }
            }
            fresh_store.shrink_to_fit();

            let mut old_workers = Vec::new();
            let had_usn = !usn_built.is_empty();
            {
                let _life = self.lifecycle_lock.lock();
                if !self.rebuild_is_current(my_gen) {
                    return;
                }
                self.cancel_queries();
                {
                    let mut workers = self.usn_workers.lock();
                    for (key, _) in &todo {
                        if let Some(volume) = key
                            && let Some(worker) = workers.remove(volume)
                        {
                            worker.signal_stop();
                            old_workers.push(worker);
                        }
                    }
                }

                let mut layout = self.volumes.write();
                for (key, _) in &todo {
                    if let Some(volume) = key {
                        layout.usn_volumes.remove(volume);
                    }
                    layout.fallback_roots.retain(|root| {
                        let group = extract_windows_drive_root(&root.to_string_lossy());
                        group.as_ref() != key.as_ref()
                    });
                    layout.statuses.retain(|status| {
                        extract_windows_drive_root(status_sort_key(status)).as_ref() != key.as_ref()
                    });
                }
                for (volume, vol_roots, _, _) in &usn_built {
                    layout.usn_volumes.insert(volume.clone(), vol_roots.clone());
                    layout.statuses.push(VolumeBackendStatusDto::UsnMft {
                        volume: volume.clone(),
                    });
                }
                layout.statuses.extend(fallback_statuses);
                layout.fallback_roots.extend(fallback_roots_add);
                layout.fallback_roots = dedup_roots(std::mem::take(&mut layout.fallback_roots));

                let (fc, dc) = {
                    let mut store = self.usn_store.write();
                    store.replace_preserving_apps(fresh_store);
                    store.shrink_to_fit();
                    (store.file_count(), store.dir_count())
                };
                self.store_usn_counts(fc, dc);
                self.usn_recovery_attempts.lock().clear();

                for (volume, vol_roots, index, cursor) in usn_built {
                    if let Some(worker) =
                        self.spawn_usn_worker(volume.clone(), vol_roots, index, cursor, my_gen)
                    {
                        self.usn_workers.lock().insert(volume, worker);
                    }
                }
                if had_usn {
                    self.usn_last_updated_ts
                        .store(now_unix_ts(), Ordering::Release);
                }
                layout
                    .statuses
                    .sort_by(|a, b| status_sort_key(a).cmp(status_sort_key(b)));
                let fallback = layout.fallback_roots.clone();
                drop(layout);
                self.fallback_engine.sync_paused_only(false);
                self.fallback_engine.apply_roots(fallback);
            }
            for mut worker in old_workers {
                worker.join();
            }
        } else {
            for (key, vol_roots) in todo {
                if !self.rebuild_is_current(my_gen) {
                    return;
                }
                let snapshot = match &key {
                    Some(volume) if !needs_size => self.capture_ntfs_snapshot_auto(volume, my_gen),
                    _ => Err(if needs_size {
                        "file size limit requires directory metadata (文件大小上限规则需要目录元数据)".to_owned()
                    } else {
                        "unsupported volume path for NTFS USN (路径不支持 NTFS USN，降级目录索引)"
                            .to_owned()
                    }),
                };

                // Build UsnVolumeIndex off-lock into a per-volume IndexStore.
                let mut built = None;
                let mut snapshot_err: Option<String> = None;
                match snapshot {
                    Ok(snapshot) => {
                        if !self.rebuild_is_current(my_gen) {
                            return;
                        }
                        let cursor = snapshot.cursor.clone();
                        let mut vol_store = IndexStore::new_compact_usn();
                        let index = UsnVolumeIndex::from_snapshot(
                            snapshot,
                            &vol_roots,
                            &matcher,
                            &mut vol_store,
                        );
                        vol_store.shrink_to_fit();
                        built = Some((index, cursor, vol_store));
                    }
                    Err(reason) => snapshot_err = Some(reason),
                }

                let old_worker = {
                    let _life = self.lifecycle_lock.lock();
                    if !self.rebuild_is_current(my_gen) {
                        return;
                    }
                    self.cancel_queries();
                    let mut layout = self.volumes.write();
                    let mut store = self.usn_store.write();
                    let worker = key
                        .as_ref()
                        .and_then(|volume| self.usn_workers.lock().remove(volume));
                    if let Some(worker) = &worker {
                        worker.signal_stop();
                    }
                    let other_usn_indexes = self.active_usn_indices();
                    if let Some(volume) = &key
                        && let Some(old) = layout.usn_volumes.remove(volume)
                    {
                        for root in old {
                            store.remove_path(&root);
                        }
                    }
                    layout.fallback_roots.retain(|root| {
                        let group = extract_windows_drive_root(&root.to_string_lossy());
                        group != key
                    });
                    layout.statuses.retain(|status| {
                        extract_windows_drive_root(status_sort_key(status)) != key
                    });
                    match (key.clone(), built) {
                        (Some(volume), Some((mut index, cursor, vol_store))) => {
                            let absorb_remap = store.absorb_from_with_remap(&vol_store);
                            index.remap_store_indices(&absorb_remap);
                            if let Some(compact_remap) = store.maybe_compact_with_remap() {
                                index.remap_store_indices(&compact_remap);
                                Self::remap_usn_indices_locked(
                                    &store,
                                    &other_usn_indexes,
                                    &compact_remap,
                                );
                            } else {
                                Self::sweep_usn_indices_locked(&store, &other_usn_indexes);
                                index.prune_dead_store_refs(&store);
                            }
                            store.shrink_to_fit();
                            if let Some(new_worker) = self.spawn_usn_worker(
                                volume.clone(),
                                vol_roots.clone(),
                                index,
                                cursor,
                                my_gen,
                            ) {
                                self.usn_workers.lock().insert(volume.clone(), new_worker);
                            }
                            layout.usn_volumes.insert(volume.clone(), vol_roots.clone());
                            layout.statuses.push(VolumeBackendStatusDto::UsnMft {
                                volume: volume.clone(),
                            });
                            self.usn_last_updated_ts
                                .store(now_unix_ts(), Ordering::Release);
                        }
                        _ => {
                            let reason =
                                snapshot_err.unwrap_or_else(|| "unsupported volume".into());
                            push_group_fallback_statuses(
                                &mut layout.statuses,
                                &key,
                                &vol_roots,
                                &reason,
                            );
                            layout.fallback_roots.extend(vol_roots);
                        }
                    }
                    self.store_usn_counts(store.file_count(), store.dir_count());
                    layout
                        .statuses
                        .sort_by(|a, b| status_sort_key(a).cmp(status_sort_key(b)));
                    let fallback = layout.fallback_roots.clone();
                    drop(store);
                    drop(layout);
                    self.fallback_engine.sync_paused_only(false);
                    self.fallback_engine.apply_roots(fallback);
                    worker
                };
                if let Some(mut worker) = old_worker {
                    worker.join();
                }
            }
        }

        {
            let _life = self.lifecycle_lock.lock();
            if self.rebuild_is_current(my_gen) {
                *self.pending_groups.lock() = Some(HashSet::new());
            }
        }
        self.note_activity();
        nianova_platform::trim_current_process_working_set();
    }

    fn spawn_usn_volume_rebuild(self: &Arc<Self>, volumes: Vec<String>, expected_gen: u64) -> bool {
        self.active_rebuilds.fetch_add(1, Ordering::AcqRel);
        let state = Arc::clone(self);
        let spawn_res = std::thread::Builder::new()
            .name("nianova-indexd-usn-rescan".into())
            .spawn(move || {
                let _guard = ActiveRebuildGuard {
                    counter: Arc::clone(&state.active_rebuilds),
                };
                state.run_usn_volume_rebuild(volumes, expected_gen);
            });
        match spawn_res {
            Ok(handle) => {
                self.push_rebuild_handle(handle);
                true
            }
            Err(err) => {
                self.active_rebuilds.fetch_sub(1, Ordering::AcqRel);
                warn!("failed to spawn USN volume rescan thread: {err}");
                false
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
        self.note_activity();

        for (volume_root, vol_roots) in current_usn {
            if !self.rebuild_is_current(expected_gen) {
                return;
            }
            let snapshot = self.capture_ntfs_snapshot_auto(&volume_root, expected_gen);
            if !self.rebuild_is_current(expected_gen) {
                return;
            }

            // Build UsnVolumeIndex outside usn_store write lock so queries and GetStatus stay responsive.
            let matcher = Arc::clone(&self.exclusion.read().1);
            let mut built = None;
            let mut snapshot_err: Option<String> = None;
            match snapshot {
                Ok(snapshot) => {
                    let cursor = snapshot.cursor.clone();
                    let mut vol_store = IndexStore::new_compact_usn();
                    let index = UsnVolumeIndex::from_snapshot(
                        snapshot,
                        &vol_roots,
                        &matcher,
                        &mut vol_store,
                    );
                    vol_store.shrink_to_fit();
                    built = Some((index, cursor, vol_store));
                }
                Err(reason) => snapshot_err = Some(reason),
            }
            if !self.rebuild_is_current(expected_gen) {
                return;
            }

            // Worker joins must be outside lifecycle_lock. A superseding rebuild
            // always replaces all workers, including the one stopped here.
            self.stop_specific_usn_workers(std::slice::from_ref(&volume_root));
            let _life = self.lifecycle_lock.lock();
            if !self.rebuild_is_current(expected_gen) {
                return;
            }
            self.cancel_queries();
            let other_usn_indexes = self.active_usn_indices();
            {
                let mut store = self.usn_store.write();
                for root in &vol_roots {
                    store.remove_path(root);
                }
                if let Some((index, _, vol_store)) = built.as_mut() {
                    let absorb_remap = store.absorb_from_with_remap(vol_store);
                    index.remap_store_indices(&absorb_remap);
                }
                if let Some(compact_remap) = store.maybe_compact_with_remap() {
                    if let Some((index, _, _)) = built.as_mut() {
                        index.remap_store_indices(&compact_remap);
                    }
                    Self::remap_usn_indices_locked(&store, &other_usn_indexes, &compact_remap);
                } else {
                    Self::sweep_usn_indices_locked(&store, &other_usn_indexes);
                    if let Some((index, _, _)) = built.as_mut() {
                        index.prune_dead_store_refs(&store);
                    }
                }
                store.shrink_to_fit();
                self.store_usn_counts(store.file_count(), store.dir_count());
            }
            self.usn_last_updated_ts
                .store(now_unix_ts(), Ordering::Release);
            match (built, snapshot_err) {
                (Some((index, cursor, _)), _) => {
                    if let Some(worker) = self.spawn_usn_worker(
                        volume_root.clone(),
                        vol_roots,
                        index,
                        cursor,
                        expected_gen,
                    ) {
                        self.usn_workers.lock().insert(volume_root, worker);
                    }
                }
                (None, reason) => {
                    let reason = reason.unwrap_or_else(|| "unsupported volume".into());
                    self.move_to_fallback(&volume_root, &vol_roots, reason);
                }
            }
        }
        self.note_activity();
        nianova_platform::trim_current_process_working_set();
    }

    /// Called under lifecycle_lock. A successful handoff retires this poller:
    /// the replacement snapshot supplies both a complete subtree and a new cursor.
    fn apply_usn_batch(
        self: &Arc<Self>,
        index: &Mutex<UsnVolumeIndex>,
        events: &[UsnRecordEvent],
        generation: u64,
    ) -> bool {
        {
            let idx = index.lock();
            let might_touch_tracked = idx.batch_might_touch_tracked(events);
            self.usn_dirty_since_trim.store(true, Ordering::Release);
            if !might_touch_tracked && !idx.needs_refresh() {
                return false;
            }
        }
        let matcher = Arc::clone(&self.exclusion.read().1);
        let mut usn_indexes = self.active_usn_indices();
        let volume_root = {
            let mut store = self.usn_store.write();
            let mut idx = index.lock();
            let changed = idx.apply_events(events, &matcher, &mut store);
            let refresh = idx.needs_refresh().then(|| idx.volume_root().to_owned());
            if changed {
                if let Some(remap) = store.maybe_compact_with_remap() {
                    idx.remap_store_indices(&remap);
                    idx.prune_dead_store_refs(&store);
                    drop(idx);
                    usn_indexes.retain(|handle| !std::ptr::eq(handle.as_ref(), index));
                    Self::remap_usn_indices_locked(&store, &usn_indexes, &remap);
                    store.shrink_to_fit();
                }
                self.store_usn_counts(store.file_count(), store.dir_count());
                self.usn_last_updated_ts
                    .store(now_unix_ts(), Ordering::Release);
            }
            refresh
        };
        volume_root.is_some_and(|root| self.spawn_usn_volume_rebuild(vec![root], generation))
    }

    fn spawn_usn_worker(
        self: &Arc<Self>,
        volume_root: String,
        vol_roots: Vec<PathBuf>,
        usn_index: UsnVolumeIndex,
        mut cursor: UsnJournalCursor,
        _my_gen: u64,
    ) -> Option<UsnWorker> {
        let wake_event = match UsnWakeEvent::new() {
            Ok(event) => Arc::new(event),
            Err(err) => {
                warn!("failed to create USN wake event: {err}");
                return None;
            }
        };
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let worker_wake = Arc::clone(&wake_event);
        let state = Arc::clone(self);
        let shared_usn_index = Arc::new(Mutex::new(usn_index));
        let thread_usn_index = Arc::clone(&shared_usn_index);
        let thread_name = format!(
            "nianova-indexd-usn-{}",
            volume_root
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        );

        let res = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let report_fallback =
                    |reason: &UsnUnavailableReason, extra_reason: Option<String>| {
                        let base_reason = describe_usn_unavailable(reason);
                        let reason_str = extra_reason.unwrap_or(base_reason);
                        warn!(
                            volume = %volume_root,
                            reason = %reason_str,
                            "USN 监控不可用，降级到目录索引回退"
                        );
                        let current_roots = state
                            .volumes
                            .read()
                            .usn_volumes
                            .get(&volume_root)
                            .cloned()
                            .unwrap_or_else(|| vol_roots.clone());
                        state.transition_volume_to_fallback(
                            &volume_root,
                            &current_roots,
                            reason_str,
                            state.rebuild_gen.load(Ordering::Acquire),
                            &worker_stop,
                        );
                    };

                let mut reader = match UsnVolumeReader::open(&volume_root) {
                    Ok(reader) => reader,
                    Err(reason) => {
                        report_fallback(&reason, None);
                        return;
                    }
                };

                while !worker_stop.load(Ordering::Acquire)
                    && !state.stop_flag.load(Ordering::Acquire)
                {
                    // Manual-reset event: reset before re-checking stop flags so a signal
                    // racing with reset is either observed here or wakes the blocking wait.
                    worker_wake.reset();
                    if worker_stop.load(Ordering::Acquire)
                        || state.stop_flag.load(Ordering::Acquire)
                    {
                        break;
                    }
                    state.maybe_trim_working_set_if_idle();
                    let wait_timeout = state.usn_wait_timeout();
                    if state.paused.load(Ordering::Acquire) {
                        worker_wake.wait(wait_timeout);
                        continue;
                    }

                    match reader.wait_and_read_changes(
                        &cursor,
                        USN_REASON_MASK,
                        &worker_wake,
                        wait_timeout,
                    ) {
                        Ok(UsnWaitOutcome::Changes(next_cursor, events)) => {
                            // A successful journal read resets the consecutive recovery streak.
                            state.usn_recovery_attempts.lock().remove(&volume_root);
                            if !events.is_empty() || thread_usn_index.lock().needs_refresh() {
                                let _life = state.lifecycle_lock.lock();
                                let generation = state.rebuild_gen.load(Ordering::Acquire);
                                if worker_stop.load(Ordering::Acquire)
                                    || !state.rebuild_is_current(generation)
                                {
                                    // Do not advance the cursor while paused. Resume replays the batch.
                                    continue;
                                }
                                if let Some(roots) =
                                    state.volumes.read().usn_volumes.get(&volume_root)
                                {
                                    thread_usn_index.lock().update_roots(roots);
                                }
                                if state.apply_usn_batch(&thread_usn_index, &events, generation) {
                                    break;
                                }
                            }
                            cursor = next_cursor;
                            if state.idle_duration() >= IDLE_TRIM_AFTER
                                && !state.is_scanning_for_idle_trim()
                            {
                                state.maybe_trim_working_set_if_idle();
                                let delay = state
                                    .usn_wait_timeout()
                                    .unwrap_or(IDLE_USN_COALESCE)
                                    .min(IDLE_USN_COALESCE);
                                worker_wake.wait(Some(delay));
                            } else if !events.is_empty() {
                                worker_wake.wait(Some(ACTIVE_USN_COALESCE));
                            }
                        }
                        Ok(UsnWaitOutcome::Woken) => continue,
                        Ok(UsnWaitOutcome::TimedOut) => continue,
                        Err(reason) => {
                            let recoverable = reason.is_journal_recoverable()
                                || matches!(reason, UsnUnavailableReason::JournalInactive);
                            if recoverable {
                                let attempt = {
                                    let mut counts = state.usn_recovery_attempts.lock();
                                    let slot = counts.entry(volume_root.clone()).or_insert(0);
                                    *slot = slot.saturating_add(1);
                                    *slot
                                };
                                match decide_usn_recovery_step(attempt) {
                                    UsnRecoveryStep::RetryInPlace { attempt, backoff } => {
                                        info!(
                                            volume = %volume_root,
                                            attempt,
                                            reason = %describe_usn_unavailable(&reason),
                                            "USN 游标失效/环回，准备退避后原地重建快照自愈"
                                        );
                                        let deadline = Instant::now() + backoff;
                                        let mut aborted = false;
                                        while Instant::now() < deadline {
                                            if worker_stop.load(Ordering::Acquire)
                                                || state.stop_flag.load(Ordering::Acquire)
                                            {
                                                aborted = true;
                                                break;
                                            }
                                            let remaining =
                                                deadline.saturating_duration_since(Instant::now());
                                            std::thread::sleep(
                                                remaining.min(Duration::from_millis(25)),
                                            );
                                        }
                                        if aborted
                                            || worker_stop.load(Ordering::Acquire)
                                            || state.stop_flag.load(Ordering::Acquire)
                                        {
                                            break;
                                        }
                                        let generation = state.rebuild_gen.load(Ordering::Acquire);
                                        if !state.rebuild_is_current(generation) {
                                            // Paused or superseded: lifecycle rebuild handles resume.
                                            break;
                                        }
                                        // In-place recovery: rebuild MFT snapshot atomically and
                                        // retire this worker. NEVER call transition_volume_to_fallback here.
                                        if state.spawn_usn_volume_rebuild(
                                            vec![volume_root.clone()],
                                            generation,
                                        ) {
                                            break;
                                        }
                                        warn!(
                                            volume = %volume_root,
                                            "原地 USN 自愈重建线程启动失败，进入降级处理"
                                        );
                                    }
                                    UsnRecoveryStep::FallbackAfterExhaustedRetries => {
                                        warn!(
                                            volume = %volume_root,
                                            "USN 连续原地自愈失败已达 3 次，正式降级到目录回退"
                                        );
                                    }
                                }
                                report_fallback(
                                    &reason,
                                    Some(format!(
                                        "USN 连续原地自愈失败（{}），已降级目录回退",
                                        describe_usn_unavailable(&reason)
                                    )),
                                );
                                break;
                            }
                            report_fallback(&reason, None);
                            break;
                        }
                    }
                }
            });

        match res {
            Ok(handle) => Some(UsnWorker {
                stop_flag,
                wake_event,
                handle: Some(handle),
                usn_index: shared_usn_index,
            }),
            Err(err) => {
                warn!("failed to spawn USN worker thread: {err}");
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

        self.move_to_fallback(volume_root, vol_roots, reason);
    }

    fn move_to_fallback(&self, volume_root: &str, vol_roots: &[PathBuf], reason: String) {
        self.usn_recovery_attempts.lock().remove(volume_root);
        self.cancel_queries();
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
                (store.file_count(), store.dir_count())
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

        if self.paused.load(Ordering::Acquire) {
            self.pending_rebuild.store(true, Ordering::Release);
        } else if !updated_fallback_roots.is_empty() {
            self.fallback_engine.sync_paused_only(false);
            self.fallback_engine.apply_roots(updated_fallback_roots);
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

    /// Collects shared `UsnVolumeIndex` handles and drops the `usn_workers` lock
    /// immediately so callers never hold `usn_workers` while locking store/index.
    fn active_usn_indices(&self) -> Vec<Arc<Mutex<UsnVolumeIndex>>> {
        self.usn_workers
            .lock()
            .values()
            .map(|w| Arc::clone(&w.usn_index))
            .collect()
    }

    /// Caller holds `usn_store` write guard (and `lifecycle_lock`); lock order `usn_store -> usn_index`.
    fn remap_usn_indices_locked(
        store: &IndexStore,
        indexes: &[Arc<Mutex<UsnVolumeIndex>>],
        remap: &[u32],
    ) {
        for handle in indexes {
            let mut idx = handle.lock();
            idx.remap_store_indices(remap);
            idx.prune_dead_store_refs(store);
        }
    }

    /// Caller holds `usn_store` write guard; cleans dead leaf refs when compaction did not run.
    fn sweep_usn_indices_locked(store: &IndexStore, indexes: &[Arc<Mutex<UsnVolumeIndex>>]) {
        for handle in indexes {
            handle.lock().prune_dead_store_refs(store);
        }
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
            worker.wake_event.signal();
        }
    }

    fn stop_all(&self) {
        let workers = {
            let _life = self.lifecycle_lock.lock();
            self.stop_flag.store(true, Ordering::Release);
            self.capture_cancel.lock().store(true, Ordering::Release);
            self.cancel_queries();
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

/// Read-only Named Pipe IPC server powering `nianova-indexd`.
pub struct IndexdServer {
    listener: PlatformIpcListener,
    pipe_name: String,
    state: Arc<IndexdState>,
    active_clients: Arc<AtomicUsize>,
    client_threads: Mutex<Vec<JoinHandle<()>>>,
    accept_running: AtomicBool,
    volume_monitor: Mutex<Option<JoinHandle<()>>>,
}

impl IndexdServer {
    /// Binds a new IPC listener using `config`.
    pub fn bind(config: IndexdConfig) -> Result<Self> {
        let listener = PlatformIpcListener::bind(&config.pipe_name, config.allowed_sid.as_deref())
            .with_context(|| format!("failed to bind IPC pipe {:?}", config.pipe_name))?;
        #[cfg(not(test))]
        let state = Arc::new(IndexdState::with_mmap_cache_dir(config.mmap_cache_dir)?);
        #[cfg(test)]
        let state = Arc::new(IndexdState::new()?);
        Ok(Self {
            pipe_name: listener.pipe_name().to_owned(),
            listener,
            state,
            active_clients: Arc::new(AtomicUsize::new(0)),
            client_threads: Mutex::new(Vec::new()),
            accept_running: AtomicBool::new(false),
            volume_monitor: Mutex::new(None),
        })
    }

    /// Returns the validated logical pipe name bound by this server.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Runs the blocking accept loop until [`Self::stop`] is called.
    pub fn run(&self) {
        self.accept_running.store(true, Ordering::Release);
        info!(pipe = %self.pipe_name, version = SERVICE_VERSION, "nianova-indexd IPC server listening");

        let state = Arc::clone(&self.state);
        if let Ok(thread) = std::thread::Builder::new()
            .name("nianova-volume-monitor".into())
            .spawn(move || {
                while !state.stop_flag.load(Ordering::Acquire) {
                    {
                        let _transition = state.volume_transition.lock();
                        state.reconcile_volumes();
                    }
                    state.maybe_trim_working_set_if_idle();
                    let interval = if state.idle_duration() >= IDLE_TRIM_AFTER {
                        VOLUME_MONITOR_IDLE_INTERVAL
                    } else {
                        Duration::from_secs(2)
                    };
                    std::thread::park_timeout(interval);
                }
            })
        {
            *self.volume_monitor.lock() = Some(thread);
        }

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
                .name("nianova-indexd-client".into())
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
        info!(pipe = %self.pipe_name, "nianova-indexd IPC server accept loop stopped");
    }

    /// Signals shutdown, stops background indexing workers, joins client threads (bounded by
    /// `CLIENT_IO_TIMEOUT` so non-elevated recycle-mode pipe handles are returned before the
    /// wake connect), and wakes the blocking `accept()` call.
    pub fn stop(&self) {
        self.state.stop_all();
        if let Some(thread) = self.volume_monitor.lock().take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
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
            .name("nianova-indexd-accept".into())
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
    let mut last_active = Instant::now();
    while !state.stop_flag.load(Ordering::Acquire) {
        let req: IndexRequest = match read_frame_idle_aware::<_, IndexRequest>(&mut stream) {
            Ok(Some(req)) => req,
            Ok(None) => {
                // Timed out at a clean 0-byte frame boundary: stream is still aligned.
                if state.stop_flag.load(Ordering::Acquire)
                    || last_active.elapsed() >= CLIENT_IDLE_TIMEOUT
                {
                    debug!("IPC client idle limit reached or server stopping; closing connection");
                    break;
                }
                state.maybe_trim_working_set_if_idle();
                continue;
            }
            Err(IpcFrameError::Io(ref err)) if err.kind() == ErrorKind::UnexpectedEof => {
                debug!("IPC client disconnected cleanly");
                break;
            }
            Err(err) => {
                warn!(error = %err, "closing IPC client after mid-frame timeout or invalid frame");
                break;
            }
        };

        if state.stop_flag.load(Ordering::Acquire) {
            break;
        }
        last_active = Instant::now();
        let resp = state.handle_request(req);
        if let Err(err) = write_frame(&mut stream, &resp) {
            debug!(error = %err, "failed to write IPC response; closing client");
            break;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsnRecoveryStep {
    /// Perform in-place MFT snapshot rebuild after the given backoff duration.
    RetryInPlace { attempt: u8, backoff: Duration },
    /// Three consecutive self-heals failed: transition volume to directory fallback.
    FallbackAfterExhaustedRetries,
}

/// Pure decision for the USN worker self-heal state machine given the 1-based
/// consecutive failure attempt number (resets to 0/removed on a successful read).
pub(crate) fn decide_usn_recovery_step(attempt: u8) -> UsnRecoveryStep {
    match attempt {
        1 => UsnRecoveryStep::RetryInPlace {
            attempt: 1,
            backoff: Duration::from_millis(200),
        },
        2 => UsnRecoveryStep::RetryInPlace {
            attempt: 2,
            backoff: Duration::from_millis(500),
        },
        3 => UsnRecoveryStep::RetryInPlace {
            attempt: 3,
            backoff: Duration::from_millis(1000),
        },
        _ => UsnRecoveryStep::FallbackAfterExhaustedRetries,
    }
}

fn describe_usn_unavailable(reason: &UsnUnavailableReason) -> String {
    match reason {
        UsnUnavailableReason::AccessDenied => {
            "权限不足：访问 NTFS 卷被拒绝（需管理员权限）".to_owned()
        }
        UsnUnavailableReason::NotNtfs => "非 NTFS 文件系统，不支持 USN 日志".to_owned(),
        UsnUnavailableReason::JournalInactive => "NTFS USN 日志未激活或已被重置".to_owned(),
        UsnUnavailableReason::JournalNotActive => "NTFS 变更日志未启用且无法自动创建".to_owned(),
        UsnUnavailableReason::JournalEntryDeleted => {
            "NTFS USN 日志游标已过期或被环回覆盖".to_owned()
        }
        UsnUnavailableReason::JournalDeleting => "NTFS USN 日志正在删除中，暂时不可用".to_owned(),
        UsnUnavailableReason::UnsupportedPlatform => "当前平台不支持 NTFS USN 日志".to_owned(),
        UsnUnavailableReason::Io(msg) => {
            if msg.contains("size limit") || msg.contains("NTFS USN") {
                msg.clone()
            } else if msg == "cancelled" {
                "USN 枚举已取消".to_owned()
            } else {
                format!("NTFS USN 读取失败（{msg}）")
            }
        }
    }
}

fn status_sort_key(status: &VolumeBackendStatusDto) -> &str {
    match status {
        VolumeBackendStatusDto::UsnMft { volume } => volume,
        VolumeBackendStatusDto::DirFallback { volume, .. } => volume,
    }
}

fn push_group_fallback_statuses(
    statuses: &mut Vec<VolumeBackendStatusDto>,
    key: &Option<String>,
    vol_roots: &[PathBuf],
    reason: &str,
) {
    if let Some(volume) = key {
        statuses.push(VolumeBackendStatusDto::DirFallback {
            volume: volume.clone(),
            reason: reason.to_owned(),
        });
    } else {
        for root in vol_roots {
            statuses.push(VolumeBackendStatusDto::DirFallback {
                volume: root.to_string_lossy().into_owned(),
                reason: reason.to_owned(),
            });
        }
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
                    decrement_category(&mut counts, item.file_entry.as_ref().map(|e| e.category));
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
            .then_with(|| {
                a_item
                    .title
                    .chars()
                    .count()
                    .cmp(&b_item.title.chars().count())
            })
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
        let vol = extract_windows_drive_root(&root.to_string_lossy());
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

fn valid_app_paths(paths: &[String]) -> bool {
    paths.len() <= 50_000
        && paths
            .iter()
            .all(|p| !p.is_empty() && !p.contains('\0') && p.len() <= 32_768)
}

fn valid_search_context(context: &SearchContextDto) -> bool {
    context.now_ms >= 0
        && context.usage.len() <= MAX_MRU_BOOST
        && context
            .usage
            .iter()
            .all(|row| !row.path.is_empty() && !row.path.contains('\0') && row.path.len() <= 32_768)
}

fn query_error(code: &str) -> IndexResponse {
    IndexResponse::Error {
        code: code.to_owned(),
        message: code.to_owned(),
    }
}

fn parse_bound_root(dto: BoundRootDto) -> std::result::Result<BoundRoot, String> {
    let configured_path = validate_index_root(&dto.configured_path)?;
    if dto.relative_path.contains('\0') || dto.relative_path.len() > 32_768 {
        return Err("invalid relative path".into());
    }
    let relative_path = PathBuf::from(dto.relative_path);
    if !nianova_index::relative_volume_path(&relative_path) {
        return Err("path must stay under its volume mount".into());
    }
    let volume = dto
        .volume
        .map(|v| {
            if v.guid.is_empty() || v.guid.len() > 128 || v.guid.contains('\0') {
                return Err("invalid volume identity".to_owned());
            }
            Ok(VolumeIdentity {
                guid: v.guid,
                serial: v.serial,
            })
        })
        .transpose()?;
    Ok(BoundRoot {
        configured_path,
        relative_path,
        volume,
    })
}

/// Validates a root path received in `IndexRequest::SetRoots`.
///
/// Rejects empty/whitespace strings, embedded NUL bytes, relative paths, UNC shares, and Win32
/// device/volume namespaces. Only standard `X:\...` / `X:/...` and extended local
/// drive paths `\\?\X:\...` / `\\?\X:/...` are accepted.
pub(crate) fn validate_index_root(raw: &str) -> std::result::Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("index root cannot contain NUL bytes".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("index root cannot be empty".to_owned());
    }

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
    let is_drive_root =
        replaced.len() == 3 && replaced.as_bytes()[1] == b':' && replaced.as_bytes()[2] == b'/';
    if replaced.len() > 1 && !is_drive_root {
        while replaced.ends_with('/') {
            replaced.pop();
        }
    }
    replaced.to_lowercase()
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
    let mut kept: Vec<(String, PathBuf)> = Vec::with_capacity(roots.len());
    for root in roots {
        let key = normalize_match_key(&root.to_string_lossy());
        if key.is_empty()
            || kept
                .iter()
                .any(|(parent, _)| is_same_or_descendant(&key, parent))
        {
            continue;
        }
        kept.retain(|(existing, _)| !is_same_or_descendant(existing, &key));
        kept.push((key, root));
    }
    kept.into_iter().map(|(_, root)| root).collect()
}

fn now_unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
use tests::RebuildGate;
#[cfg(test)]
mod tests;
