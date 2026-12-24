//! Hybrid IPC client state machine connecting to `nianova-indexd` with automatic local fallback.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use nianova_ext_sdk::{FileCategory, FileEntry, Result, SearchResultItem};
use nianova_ipc::{
    CategoryCountsDto, IndexRequest, IndexResponse, IndexStatusDto, PROTOCOL_VERSION, SearchHitDto,
    VolumeBackendStatusDto, read_frame, write_frame,
};
use nianova_platform::{
    PlatformIpcStream, PlatformVolumes, VolumeBackend, VolumeDescriptor, bind_root,
};
use parking_lot::{Condvar, Mutex, RwLock};
use tracing::{debug, warn};

use crate::arena::{CategoryCounts, IndexMode, IndexStats, IndexStore};
use crate::engine::{FallbackIndexEngine, SnapshotCallback, StatusCallback, dedup_roots};
use crate::exclusion::{ExclusionConfig, ExclusionMatcher, RuleDiff, normalize_dir_key};
use crate::ipc_conv::{
    category_counts_from_dto, exclusion_config_to_dto, index_mode_from_dto, rule_diff_from_dto,
};
use crate::snapshot::SnapshotLoadStatus;
use crate::{BoundRoot, VolumeRegistry};

use crate::browse::{
    self, BrowseCursor, BrowseError, BrowsePage, BrowseRequest, RecommendationGroup, SearchRevision,
};
use crate::ipc_conv::{
    browse_cursor_from_dto, browse_cursor_to_dto, ranking_context_to_dto, search_revision_from_dto,
};
use crate::ranking::RankingContext;

pub struct RankedQuery {
    pub query: String,
    pub category: FileCategory,
    pub limit: usize,
    pub context: Arc<RankingContext>,
}

const DEFAULT_CONNECT_RETRY: Duration = Duration::from_secs(5);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_HANDSHAKE_SYNC_ATTEMPTS: usize = 3;

struct ClientShared {
    pipe_name: Option<String>,
    connect_retry: Duration,
    poll_interval: Duration,
    connect_timeout: Duration,
    connected: AtomicBool,
    in_lifecycle_transition: AtomicBool,
    paused: AtomicBool,
    stop_flag: AtomicBool,
    query_gen: AtomicU64,
    state_version: AtomicU64,
    connection_epoch: AtomicU64,
    lifecycle_lock: Mutex<()>,
    current_config: RwLock<ExclusionConfig>,
    volume_backend: Arc<dyn VolumeBackend>,
    volumes: RwLock<Vec<VolumeDescriptor>>,
    bound_roots: Mutex<Option<VolumeRegistry>>,
    bound_exclusions: RwLock<Vec<(String, BoundRoot)>>,
    roots_initialized: AtomicBool,
    last_roots: RwLock<Vec<PathBuf>>,
    remote: Mutex<Option<PlatformIpcStream>>,
    remote_status: RwLock<Option<IndexStatusDto>>,
    service_version: RwLock<Option<String>>,
    apps_store: Arc<RwLock<IndexStore>>,
    apps_revision: AtomicU64,
    local_fallback: Arc<FallbackIndexEngine>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    snapshot_callback: Mutex<Option<SnapshotCallback>>,
    snapshot_pending: AtomicBool,
    wake_flag: Mutex<bool>,
    wake_cvar: Condvar,
}

/// Unified index engine that connects to `nianova-indexd` over IPC and transparently falls back
/// to [`FallbackIndexEngine`] when the daemon is absent, incompatible, or disconnects.
pub struct HybridIndexEngine {
    shared: Arc<ClientShared>,
    health_thread: Mutex<Option<JoinHandle<()>>>,
}

impl HybridIndexEngine {
    /// Creates a hybrid engine using default retry (5s), health poll (2s), and connect timeout (200ms).
    pub fn new(config: ExclusionConfig, pipe_name: Option<String>) -> Result<Self> {
        Self::with_intervals(
            config,
            pipe_name,
            DEFAULT_CONNECT_RETRY,
            DEFAULT_POLL_INTERVAL,
            DEFAULT_CONNECT_TIMEOUT,
        )
    }

    /// Creates a hybrid engine with explicit connection retry, poll, and connect timeout intervals.
    pub fn with_intervals(
        config: ExclusionConfig,
        pipe_name: Option<String>,
        connect_retry: Duration,
        poll_interval: Duration,
        connect_timeout: Duration,
    ) -> Result<Self> {
        Self::with_volume_backend(
            config,
            pipe_name,
            connect_retry,
            poll_interval,
            connect_timeout,
            Arc::new(PlatformVolumes),
        )
    }

    pub fn with_volume_backend(
        config: ExclusionConfig,
        pipe_name: Option<String>,
        connect_retry: Duration,
        poll_interval: Duration,
        connect_timeout: Duration,
        volume_backend: Arc<dyn VolumeBackend>,
    ) -> Result<Self> {
        let local_fallback = Arc::new(FallbackIndexEngine::new(config.clone())?);
        let shared = Arc::new(ClientShared {
            pipe_name,
            connect_retry,
            poll_interval,
            connect_timeout,
            connected: AtomicBool::new(false),
            in_lifecycle_transition: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            query_gen: AtomicU64::new(0),
            state_version: AtomicU64::new(0),
            connection_epoch: AtomicU64::new(0),
            lifecycle_lock: Mutex::new(()),
            current_config: RwLock::new(config),
            volume_backend,
            volumes: RwLock::new(Vec::new()),
            bound_roots: Mutex::new(None),
            bound_exclusions: RwLock::new(Vec::new()),
            roots_initialized: AtomicBool::new(false),
            last_roots: RwLock::new(Vec::new()),
            remote: Mutex::new(None),
            remote_status: RwLock::new(None),
            service_version: RwLock::new(None),
            apps_store: Arc::new(RwLock::new(IndexStore::new())),
            apps_revision: AtomicU64::new(0),
            local_fallback,
            status_callback: Arc::new(Mutex::new(None)),
            snapshot_callback: Mutex::new(None),
            snapshot_pending: AtomicBool::new(false),
            wake_flag: Mutex::new(false),
            wake_cvar: Condvar::new(),
        });

        // Register a single forwarding callback on local_fallback; suppresses events while
        // connected or inside lifecycle transitions so callbacks never fire under lifecycle_lock.
        let weak = Arc::downgrade(&shared);
        shared.local_fallback.set_status_callback(Arc::new(move || {
            if let Some(cb_shared) = weak.upgrade()
                && !cb_shared.connected.load(Ordering::Acquire)
                && !cb_shared.in_lifecycle_transition.load(Ordering::Acquire)
            {
                notify_status(&cb_shared.status_callback);
            }
        }));

        let weak = Arc::downgrade(&shared);
        shared
            .local_fallback
            .set_snapshot_callback(Arc::new(move || {
                if let Some(shared) = weak.upgrade() {
                    shared.snapshot_pending.store(true, Ordering::Release);
                    flush_snapshot_notification(&shared);
                }
            }));

        let health_thread = {
            let thread_shared = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name("nianova-index-ipc-health".into())
                .spawn(move || health_loop(thread_shared))
            {
                Ok(handle) => Some(handle),
                Err(err) => {
                    warn!("failed to spawn index IPC health thread: {err}");
                    None
                }
            }
        };

        Ok(Self {
            shared,
            health_thread: Mutex::new(health_thread),
        })
    }

    /// Registers a callback invoked when index status, mode, counts, or scanning state changes.
    pub fn set_status_callback(&self, cb: StatusCallback) {
        *self.shared.status_callback.lock() = Some(cb);
    }

    /// Registers a callback invoked after a local fallback cache change.
    pub fn set_snapshot_callback(&self, cb: SnapshotCallback) {
        *self.shared.snapshot_callback.lock() = Some(cb);
    }

    /// Save only a dirty local generation. None requests removal of stale cache bytes.
    pub fn persist_snapshot(&self, write: impl FnOnce(Option<&[u8]>) -> Result<()>) -> Result<()> {
        if self.shared.connected.load(Ordering::Acquire) {
            return Ok(());
        }
        self.shared.local_fallback.persist_snapshot(write)
    }

    /// Returns `true` when the local fallback index has unsaved changes (always `false` in service mode).
    pub fn is_snapshot_dirty(&self) -> bool {
        if self.shared.connected.load(Ordering::Acquire) {
            return false;
        }
        self.shared.local_fallback.is_snapshot_dirty()
    }

    /// Exports compact snapshot bytes from the local fallback index (returns `Ok(None)` in service mode).
    pub fn export_snapshot_bytes(&self) -> Result<Option<Vec<u8>>> {
        if self.shared.connected.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.shared.local_fallback.export_snapshot_bytes()
    }

    /// Loads compact snapshot bytes into the local fallback index when disconnected from `nianova-indexd`.
    pub fn load_snapshot_bytes(
        &self,
        bytes: &[u8],
        expected_roots: &[PathBuf],
    ) -> Result<SnapshotLoadStatus> {
        let status = {
            let _life = self.shared.lifecycle_lock.lock();
            let _suppress = TransitionGuard::enter(&self.shared.in_lifecycle_transition);
            if self.shared.stop_flag.load(Ordering::Acquire)
                || self.shared.connected.load(Ordering::Acquire)
            {
                return Ok(SnapshotLoadStatus::MismatchedConfig);
            }
            let status = self
                .shared
                .local_fallback
                .load_snapshot_bytes(bytes, expected_roots)?;
            if matches!(status, SnapshotLoadStatus::Loaded { .. }) {
                *self.shared.last_roots.write() = dedup_roots(expected_roots.to_vec());
                self.shared.state_version.fetch_add(1, Ordering::AcqRel);
            }
            status
        };
        if matches!(status, SnapshotLoadStatus::Loaded { .. }) {
            notify_status(&self.shared.status_callback);
        }
        Ok(status)
    }

    /// Sets indexed root directories on `nianova-indexd` (when connected) or starts a local scan.
    pub fn start_full_scan(&self, roots: Vec<PathBuf>) {
        let roots = dedup_roots(roots);
        self.transition(|shared| {
            *shared.last_roots.write() = roots.clone();
            if !shared.roots_initialized.swap(true, Ordering::AcqRel) {
                wake_health(shared);
            }
            if !shared.connected.load(Ordering::Acquire) {
                shared.local_fallback.start_full_scan(roots);
                return;
            }
            let req = IndexRequest::SetRoots {
                roots: roots
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            };
            if !matches!(send_on_remote(&shared.remote, &req), Ok(IndexResponse::Ack))
                || !refresh_remote_status(shared)
            {
                disconnect_locked(shared);
            }
        });
    }

    /// Applies the selected roots incrementally when the local index is active.
    pub fn apply_roots(&self, roots: Vec<PathBuf>) -> crate::RootChangeOutcome {
        let roots = dedup_roots(roots);
        self.transition(|shared| {
            let delta = crate::plan_root_change(&shared.last_roots.read(), &roots);
            *shared.last_roots.write() = roots.clone();
            let first = !shared.roots_initialized.swap(true, Ordering::AcqRel);
            if first {
                wake_health(shared);
            }
            if !shared.connected.load(Ordering::Acquire) {
                return shared.local_fallback.apply_roots(roots);
            }
            if first || delta.changed {
                let req = IndexRequest::SetRoots {
                    roots: roots
                        .iter()
                        .map(|root| root.to_string_lossy().into_owned())
                        .collect(),
                };
                if !matches!(send_on_remote(&shared.remote, &req), Ok(IndexResponse::Ack))
                    || !refresh_remote_status(shared)
                {
                    disconnect_locked(shared);
                }
            }
            crate::RootChangeOutcome {
                changed: delta.changed,
                scheduled_regions: if shared.paused.load(Ordering::Acquire) {
                    0
                } else {
                    delta.scan.len()
                },
                pending: shared.paused.load(Ordering::Acquire) && !delta.scan.is_empty(),
            }
        })
        .unwrap_or_default()
    }

    /// Reconciles configured roots with the current mount identities.
    pub fn apply_bound_roots(&self, roots: Vec<BoundRoot>) -> crate::RootChangeOutcome {
        let observed = self.shared.volume_backend.volumes();
        self.transition(|shared| {
            if let Ok(observed) = observed {
                *shared.volumes.write() = observed;
            }
            shared
                .bound_roots
                .lock()
                .get_or_insert_with(VolumeRegistry::default)
                .replace(roots);
            reconcile_volumes_locked(shared, true)
        })
        .unwrap_or_default()
    }

    pub fn set_bound_exclusions(&self, rules: Vec<(String, BoundRoot)>) {
        self.transition(|shared| {
            *shared.bound_exclusions.write() = rules;
            if shared.bound_roots.lock().is_some() {
                reconcile_volumes_locked(shared, true);
            }
        });
    }

    /// Sets the expected mount identities before loading the cached file index.
    pub fn prepare_bound_snapshot(
        &self,
        roots: &[BoundRoot],
        observed: &[VolumeDescriptor],
    ) -> Vec<PathBuf> {
        *self.shared.volumes.write() = observed.to_vec();
        let (paths, keys) = resolved_roots_and_keys(roots, observed);
        self.shared.local_fallback.set_snapshot_volume_keys(keys);
        paths
    }

    pub fn volume_path_key(&self, path: &Path) -> Option<(String, String)> {
        let (identity, relative) = bind_root(path, &self.shared.volumes.read())?;
        Some((
            identity.key(),
            normalize_dir_key(&relative.to_string_lossy()),
        ))
    }

    pub fn resolve_volume_path(&self, volume_key: &str, key_path: &str) -> Option<PathBuf> {
        let volumes = self.shared.volumes.read();
        let volume = volumes
            .iter()
            .find(|volume| volume.identity.key() == volume_key)?;
        BoundRoot {
            configured_path: PathBuf::new(),
            volume: Some(volume.identity.clone()),
            relative_path: PathBuf::from(key_path),
        }
        .resolve(&volumes)
    }

    /// Captures the mount identity used to render a path before queuing a shell request.
    pub fn expected_volume_key(&self, path: &Path) -> Option<(String, String)> {
        self.volume_path_key(path)
    }

    /// Confirms that a queued operation still targets its original volume.
    pub fn verify_expected_volume(&self, path: &Path, expected: Option<&(String, String)>) -> bool {
        if expected.is_none() {
            return self
                .shared
                .bound_roots
                .lock()
                .as_ref()
                .is_none_or(|registry| {
                    !registry.roots().iter().any(|root| {
                        crate::engine::is_same_or_descendant(
                            &crate::engine::normalize_root_key(path),
                            &crate::engine::normalize_root_key(&root.configured_path),
                        )
                    })
                });
        }
        self.shared
            .volume_backend
            .volumes()
            .ok()
            .and_then(|volumes| {
                bind_root(path, &volumes).map(|(id, relative)| {
                    (id.key(), normalize_dir_key(&relative.to_string_lossy()))
                })
            })
            .as_ref()
            == expected
    }

    pub fn offline_root_count(&self) -> usize {
        self.shared
            .bound_roots
            .lock()
            .as_ref()
            .map_or(0, VolumeRegistry::offline_count)
    }

    /// Serialize state mutation with handshake publication and disconnection.
    /// Never invoke the public status callback under the lifecycle mutex.
    fn transition<T>(&self, update: impl FnOnce(&ClientShared) -> T) -> Option<T> {
        let shared = &self.shared;
        let result = {
            let _life = shared.lifecycle_lock.lock();
            if shared.stop_flag.load(Ordering::Acquire) {
                return None;
            }
            let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
            let result = update(shared);
            shared.state_version.fetch_add(1, Ordering::AcqRel);
            result
        };
        flush_snapshot_notification(shared);
        notify_status(&shared.status_callback);
        Some(result)
    }

    /// Applies updated exclusion rules via IPC or incrementally on the local fallback.
    pub fn apply_exclusion_config(&self, next: ExclusionConfig) -> Result<RuleDiff> {
        ExclusionMatcher::compile(&next)?;
        self.transition(|shared| {
            let diff = shared.current_config.read().diff(&next);
            *shared.current_config.write() = next.clone();
            let next = resolved_exclusions(shared, next);
            if !shared.connected.load(Ordering::Acquire) {
                return shared.local_fallback.apply_exclusion_config(next);
            }
            let req = IndexRequest::SetExclusions {
                config: exclusion_config_to_dto(&next),
            };
            if let Ok(IndexResponse::ExclusionsApplied(dto)) = send_on_remote(&shared.remote, &req)
                && refresh_remote_status(shared)
            {
                shared.local_fallback.sync_config_only(next)?;
                return Ok(rule_diff_from_dto(dto));
            }
            disconnect_locked(shared);
            Ok(diff)
        })
        .unwrap_or_else(|| Ok(RuleDiff::default()))
    }

    /// Pauses or resumes indexing consumption.
    pub fn set_paused(&self, paused: bool) {
        self.transition(|shared| {
            shared.paused.store(paused, Ordering::Release);
            if !shared.connected.load(Ordering::Acquire) {
                shared.local_fallback.set_paused(paused);
                return;
            }
            shared.local_fallback.sync_paused_only(paused);
            if !matches!(
                send_on_remote(&shared.remote, &IndexRequest::SetPaused { paused }),
                Ok(IndexResponse::Ack)
            ) || !refresh_remote_status(shared)
            {
                disconnect_locked(shared);
            }
        });
    }

    /// Returns whether indexing is currently paused.
    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    /// Updates per-user Start Menu launcher apps retained independently of service connection state.
    pub fn set_apps(&self, apps: Vec<FileEntry>) {
        self.set_launcher_apps(apps.into_iter().map(crate::LauncherApp::from).collect());
    }

    pub fn set_launcher_apps(&self, apps: Vec<crate::LauncherApp>) {
        self.shared
            .apps_store
            .write()
            .replace_launcher_apps(apps.clone());
        self.shared.apps_revision.fetch_add(1, Ordering::AcqRel);
        self.shared.local_fallback.set_launcher_apps(apps);
        if self.shared.connected.load(Ordering::Acquire) {
            notify_status(&self.shared.status_callback);
        }
    }

    /// Returns the latest index status snapshot.
    pub fn stats(&self) -> IndexStats {
        let is_paused = self.shared.paused.load(Ordering::Acquire);
        if self.shared.connected.load(Ordering::Acquire)
            && let Some(status) = self.shared.remote_status.read().as_ref()
        {
            let paused = is_paused || status.is_paused;
            let mode = if paused {
                IndexMode::Paused
            } else {
                index_mode_from_dto(status.mode)
            };
            return IndexStats {
                mode,
                file_count: status.file_count,
                dir_count: status.dir_count,
                last_updated_ts: status.last_updated_ts,
                is_paused: paused,
                is_scanning: status.is_scanning,
                app_count: self.shared.apps_store.read().apps_slice().len(),
                offline_roots: status.offline_roots.max(self.offline_root_count()),
            };
        }
        IndexStats {
            offline_roots: self.offline_root_count(),
            ..self.shared.local_fallback.stats()
        }
    }

    /// Returns per-volume backend statuses reported by `nianova-indexd`, or empty when disconnected.
    pub fn volume_statuses(&self) -> Vec<VolumeBackendStatusDto> {
        self.shared
            .remote_status
            .read()
            .as_ref()
            .map(|s| s.volumes.clone())
            .unwrap_or_default()
    }

    /// Returns the connected `nianova-indexd` service version, or `None` when disconnected.
    pub fn service_version(&self) -> Option<String> {
        self.shared.service_version.read().clone()
    }

    /// Increments and returns the next query generation token.
    pub fn next_query_gen(&self) -> u64 {
        self.shared.query_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn catalog_paths(&self) -> Vec<String> {
        self.shared
            .apps_store
            .read()
            .apps_slice()
            .iter()
            .filter_map(|app| app.file().map(|entry| normalize_dir_key(&entry.path)))
            .collect()
    }

    fn current_query(&self, generation: u64) -> bool {
        !self.shared.stop_flag.load(Ordering::Acquire)
            && self.shared.query_gen.load(Ordering::Acquire) == generation
    }

    pub fn search_revision(&self) -> SearchRevision {
        let shared = &self.shared;
        let connection = shared.connection_epoch.load(Ordering::Acquire);
        let remote = shared.connected.load(Ordering::Acquire);
        SearchRevision {
            session: connection.wrapping_mul(2).wrapping_add(u64::from(remote)),
            files: shared.local_fallback.data_revision(),
            apps: shared.apps_revision.load(Ordering::Acquire),
            config: shared.state_version.load(Ordering::Acquire),
            volumes: shared
                .bound_roots
                .lock()
                .as_ref()
                .map_or(0, VolumeRegistry::epoch),
        }
    }

    fn request_search(
        &self,
        request: IndexRequest,
        generation: u64,
    ) -> std::result::Result<IndexResponse, BrowseError> {
        if !self.current_query(generation) {
            return Err(BrowseError::Cancelled);
        }
        let epoch = self.shared.connection_epoch.load(Ordering::Acquire);
        let result = send_on_remote(&self.shared.remote, &request);
        if !self.current_query(generation) {
            return Err(BrowseError::Cancelled);
        }
        match result {
            Ok(IndexResponse::Error { code, .. }) if code == "cursor_invalid" => {
                Err(BrowseError::CursorInvalid)
            }
            Ok(IndexResponse::Error { code, .. }) if code == "cancelled" => {
                Err(BrowseError::Cancelled)
            }
            Ok(response) => Ok(response),
            Err(err) => {
                handle_disconnect(&self.shared, epoch);
                Err(BrowseError::Unavailable(err))
            }
        }
    }

    pub fn search_ranked_page(
        &self,
        request: &crate::ranked_page::RankedPageRequest,
        generation: u64,
    ) -> std::result::Result<crate::ranked_page::RankedPage, BrowseError> {
        use crate::ranked_page::*;
        let client = self.search_revision();
        let connected = !client.session.is_multiple_of(2);
        let service = request
            .cursor
            .as_ref()
            .and_then(|cursor| cursor.revision.service);
        let revision = RankedPageRevision { client, service };
        validate_ranked_page(request, revision)?;
        if !self.current_query(generation) {
            return Err(BrowseError::Cancelled);
        }
        let rank = |store: &IndexStore| {
            self.shared
                .local_fallback
                .search_engine()
                .search_ranked_page_in_store(
                    store,
                    request,
                    &HashSet::new(),
                    &self.shared.query_gen,
                    generation,
                )
        };
        if !connected {
            let items = self
                .shared
                .local_fallback
                .with_store(rank)
                .ok_or(BrowseError::Cancelled)?;
            if client != self.search_revision() {
                return Err(BrowseError::CursorInvalid);
            }
            return Ok(finish_ranked_page(items, request, revision));
        }
        let app_paths = self.catalog_paths();
        if app_paths.len() > 50_000 {
            handle_disconnect(
                &self.shared,
                self.shared.connection_epoch.load(Ordering::Acquire),
            );
            return Err(BrowseError::CursorInvalid);
        }
        let apps = rank(&self.shared.apps_store.read()).ok_or(BrowseError::Cancelled)?;
        let cursor =
            request
                .cursor
                .as_ref()
                .map(|cursor| nianova_ipc::protocol::RankedPageCursorDto {
                    query: cursor.query.clone(),
                    category: cursor.category,
                    session_id: cursor.session_id,
                    revision: crate::ipc_conv::search_revision_to_dto(
                        cursor.revision.service.unwrap_or_default(),
                    ),
                    last_score: cursor.last_score,
                    last_key: cursor.last_key.clone(),
                });
        let wire = IndexRequest::RankedPage {
            request_id: generation,
            session_id: request.session_id,
            query: request.query.clone(),
            category: request.category,
            page_size: request.page_size,
            cursor,
            context: ranking_context_to_dto(&request.context, app_paths),
        };
        let IndexResponse::RankedPage {
            request_id,
            hits,
            counts,
            has_more,
            revision: remote,
        } = self.request_search(wire, generation)?
        else {
            return Err(BrowseError::Unavailable("索引页暂不可用".into()));
        };
        let remote = search_revision_from_dto(remote);
        if client != self.search_revision()
            || request_id != generation
            || service.is_some_and(|expected| expected != remote)
        {
            return Err(BrowseError::CursorInvalid);
        }
        let files = RankedPageCandidates {
            items: hits
                .into_iter()
                .map(|mut hit| {
                    hit.item.score = hit.score;
                    hit.item
                })
                .collect(),
            counts: category_counts_from_dto(counts),
            has_more,
        };
        let items = merge_ranked_candidates(vec![files, apps], request.page_size);
        let revision = RankedPageRevision {
            client,
            service: Some(remote),
        };
        Ok(finish_ranked_page(items, request, revision))
    }

    pub fn search_ranked(
        &self,
        request: &RankedQuery,
        generation: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        let rev = self.search_revision();
        if !self.current_query(generation) {
            return None;
        }
        let ranked = |store: &IndexStore| {
            self.shared
                .local_fallback
                .search_engine()
                .search_ranked_with_scores(
                    store,
                    &request.query,
                    request.category,
                    request.limit,
                    &request.context,
                    &HashSet::new(),
                    &self.shared.query_gen,
                    generation,
                )
        };
        if !self.shared.connected.load(Ordering::Acquire) {
            return self
                .shared
                .local_fallback
                .with_store(ranked)
                .map(|(rows, counts)| (rows.into_iter().map(|(item, _)| item).collect(), counts));
        }
        let apps = self.catalog_paths();
        if apps.len() > 50_000 {
            handle_disconnect(
                &self.shared,
                self.shared.connection_epoch.load(Ordering::Acquire),
            );
            return None;
        }
        let (app_rows, app_counts) = ranked(&self.shared.apps_store.read())?;
        match self.request_search(
            IndexRequest::RankedQuery {
                request_id: generation,
                query: request.query.clone(),
                category: request.category,
                limit: request.limit,
                context: ranking_context_to_dto(&request.context, apps),
            },
            generation,
        ) {
            Ok(IndexResponse::QueryResult {
                request_id,
                hits,
                counts,
            }) if request_id == generation && rev == self.search_revision() => {
                let mut counts = category_counts_from_dto(counts);
                counts.merge(app_counts);
                let mut rows: Vec<_> = hits
                    .into_iter()
                    .map(|hit| hit.item)
                    .chain(app_rows.into_iter().map(|(item, _)| item))
                    .collect();
                rows.sort_by_cached_key(|item| (std::cmp::Reverse(item.score), dedup_key(item)));
                rows.truncate(request.limit);
                Some((rows, counts))
            }
            _ => None,
        }
    }

    pub fn quick_recommendations(
        &self,
        category: FileCategory,
        context: &RankingContext,
        generation: u64,
    ) -> Option<Vec<SearchResultItem>> {
        let stop = || !self.current_query(generation);
        if !self.shared.connected.load(Ordering::Acquire) {
            return self
                .shared
                .local_fallback
                .with_store(|store| {
                    browse::recommendation_candidates(
                        &[store],
                        category,
                        context,
                        &HashSet::new(),
                        &stop,
                    )
                })
                .map(browse::select_recommendations);
        }
        let rev = self.search_revision();
        let paths = self.catalog_paths();
        if paths.len() > 50_000 {
            handle_disconnect(
                &self.shared,
                self.shared.connection_epoch.load(Ordering::Acquire),
            );
            return None;
        }
        let mut rows = browse::recommendation_candidates(
            &[&self.shared.apps_store.read()],
            category,
            context,
            &HashSet::new(),
            &stop,
        )?;
        let Ok(IndexResponse::Recommendations(others)) = self.request_search(
            IndexRequest::QuickRecommendations {
                category,
                context: ranking_context_to_dto(context, paths),
            },
            generation,
        ) else {
            return None;
        };
        let groups = [
            RecommendationGroup::UsedApp,
            RecommendationGroup::NewFile,
            RecommendationGroup::UsedFile,
            RecommendationGroup::App,
            RecommendationGroup::ModifiedFile,
        ];
        rows.extend(
            others
                .into_iter()
                .filter_map(|row| Some((*groups.get(row.group as usize)?, row.item))),
        );
        (rev == self.search_revision() && !stop()).then(|| browse::select_recommendations(rows))
    }

    pub fn browse(
        &self,
        request: &BrowseRequest,
        generation: u64,
    ) -> std::result::Result<BrowsePage, BrowseError> {
        let revision = self.search_revision();
        let stop = || !self.current_query(generation);
        if stop() {
            return Err(BrowseError::Cancelled);
        }
        if !self.shared.connected.load(Ordering::Acquire) {
            return self.shared.local_fallback.with_store(|store| {
                browse::browse_stores(&[store], request, self.search_revision(), &stop)
            });
        }
        if request.cursor.as_ref().is_some_and(|cursor| {
            cursor.revision.session != revision.session
                || cursor.revision.apps != revision.apps
                || cursor.revision.volumes != revision.volumes
        }) {
            return Err(BrowseError::CursorInvalid);
        }
        let paths = if request.category == FileCategory::App {
            self.catalog_paths()
        } else {
            Vec::new()
        };
        if paths.len() > 50_000 {
            handle_disconnect(
                &self.shared,
                self.shared.connection_epoch.load(Ordering::Acquire),
            );
            return Err(BrowseError::Unavailable("目录索引正在准备".into()));
        }
        let cursor = request.cursor.as_ref().map(|cursor| {
            let mut cursor = cursor.clone();
            cursor.revision.session = 0;
            cursor.revision.apps = 0;
            cursor.revision.volumes = 0;
            browse_cursor_to_dto(cursor)
        });
        let response = self.request_search(
            IndexRequest::Browse {
                category: request.category,
                page_size: request.page_size,
                cursor,
                app_paths: paths,
            },
            generation,
        )?;
        let IndexResponse::BrowsePage {
            mut items,
            counts,
            next,
            revision: remote_revision,
        } = response
        else {
            return Err(BrowseError::Unavailable("索引页暂时不可用".into()));
        };
        if revision != self.search_revision() {
            return Err(BrowseError::CursorInvalid);
        }
        let mut counts = category_counts_from_dto(counts);
        let remote_revision = search_revision_from_dto(remote_revision);
        let page_revision = SearchRevision {
            files: remote_revision.files,
            config: remote_revision.config,
            ..revision
        };
        if request.category == FileCategory::App {
            let local_req = BrowseRequest {
                cursor: request.cursor.as_ref().map(|cursor| BrowseCursor {
                    revision,
                    ..cursor.clone()
                }),
                ..request.clone()
            };
            let apps = self.shared.apps_store.read();
            let local = browse::browse_stores(&[&apps], &local_req, revision, &stop)?;
            counts.merge(local.counts);
            items.extend(local.items);
            return Ok(merge_pages(
                items,
                counts,
                request,
                page_revision,
                next.is_some() || local.next_cursor.is_some(),
            ));
        }
        Ok(BrowsePage {
            items,
            counts,
            next_cursor: next.map(|cursor| BrowseCursor {
                revision: page_revision,
                ..browse_cursor_from_dto(cursor)
            }),
            revision: page_revision,
        })
    }

    /// Runs a cancellable search, merging local launcher apps with remote hits when connected.
    pub fn search(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        if self.shared.stop_flag.load(Ordering::Acquire)
            || self.shared.query_gen.load(Ordering::Relaxed) != my_gen
        {
            return None;
        }

        if !self.shared.connected.load(Ordering::Acquire) {
            return self.fallback_search(query, category, limit, mru_boost, my_gen);
        }

        let (app_hits, app_counts) = {
            let apps = self.shared.apps_store.read();
            self.shared
                .local_fallback
                .search_engine()
                .search_with_scores(
                    &apps,
                    query,
                    category,
                    limit,
                    mru_boost,
                    &self.shared.query_gen,
                    my_gen,
                )?
        };

        if self.shared.stop_flag.load(Ordering::Acquire)
            || self.shared.query_gen.load(Ordering::Relaxed) != my_gen
        {
            return None;
        }

        let mru_vec: Vec<(String, i64)> = mru_boost.iter().map(|(k, &v)| (k.clone(), v)).collect();
        let req = IndexRequest::Query {
            request_id: my_gen,
            query: query.to_owned(),
            category,
            limit,
            mru_boost: mru_vec,
        };

        let epoch = self.shared.connection_epoch.load(Ordering::Acquire);
        let response = {
            let mut remote = self.shared.remote.lock();
            if self.shared.query_gen.load(Ordering::Acquire) != my_gen
                || self.shared.stop_flag.load(Ordering::Acquire)
            {
                return None;
            }
            match remote.as_mut() {
                Some(stream) => send_round_trip(stream, &req),
                None => Err("IPC stream disconnected".to_owned()),
            }
        };
        match response {
            Ok(IndexResponse::QueryResult {
                request_id,
                hits,
                counts,
            }) => {
                if request_id != my_gen || self.shared.query_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                Some(merge_search_results(
                    hits, counts, app_hits, app_counts, limit,
                ))
            }
            Ok(other) => {
                warn!("unexpected Query response from indexd: {other:?}");
                handle_disconnect(&self.shared, epoch);
                self.fallback_search(query, category, limit, mru_boost, my_gen)
            }
            Err(err) => {
                debug!("Query IPC failed: {err}");
                handle_disconnect(&self.shared, epoch);
                self.fallback_search(query, category, limit, mru_boost, my_gen)
            }
        }
    }

    /// Stops background health polling, local fallback scanning, and closes any active IPC stream.
    pub fn stop(&self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        self.shared.query_gen.fetch_add(1, Ordering::AcqRel);
        self.shared.status_callback.lock().take();
        self.shared.snapshot_callback.lock().take();
        {
            let _life = self.shared.lifecycle_lock.lock();
            let _suppress = TransitionGuard::enter(&self.shared.in_lifecycle_transition);
            self.shared.connected.store(false, Ordering::Release);
            *self.shared.remote.lock() = None;
            *self.shared.remote_status.write() = None;
            *self.shared.service_version.write() = None;
            self.shared.local_fallback.stop();
        }
        wake_health(&self.shared);

        let handle = self.health_thread.lock().take();
        if let Some(handle) = handle
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn simulate_connected_paused_for_test(&self, roots: Vec<PathBuf>) {
        let _life = self.shared.lifecycle_lock.lock();
        let _suppress = TransitionGuard::enter(&self.shared.in_lifecycle_transition);
        *self.shared.last_roots.write() = roots;
        self.shared.paused.store(true, Ordering::Release);
        self.shared.local_fallback.sync_paused_only(true);
        self.shared.local_fallback.stop_and_clear_files();
        self.shared.connected.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn trigger_disconnect_for_test(&self) -> bool {
        handle_disconnect(
            &self.shared,
            self.shared.connection_epoch.load(Ordering::Acquire),
        )
    }

    fn fallback_search(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        if self.shared.stop_flag.load(Ordering::Acquire)
            || self.shared.query_gen.load(Ordering::Relaxed) != my_gen
        {
            return None;
        }
        let result = self.shared.local_fallback.search_with_cancellation(
            query,
            category,
            limit,
            mru_boost,
            &self.shared.query_gen,
            my_gen,
        );
        if self.shared.query_gen.load(Ordering::Relaxed) == my_gen {
            result
        } else {
            None
        }
    }
}

impl Drop for HybridIndexEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn health_loop(shared: Arc<ClientShared>) {
    while !shared.stop_flag.load(Ordering::Acquire) {
        let check_volumes = shared.bound_roots.lock().is_some();
        if check_volumes && let Ok(observed) = shared.volume_backend.volumes() {
            let changed = {
                let _life = shared.lifecycle_lock.lock();
                let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
                *shared.volumes.write() = observed;
                let outcome = reconcile_volumes_locked(&shared, false);
                if outcome.changed {
                    shared.state_version.fetch_add(1, Ordering::AcqRel);
                }
                outcome.changed
            };
            if changed {
                flush_snapshot_notification(&shared);
                notify_status(&shared.status_callback);
            }
        }
        if shared.connected.load(Ordering::Acquire) {
            let epoch = shared.connection_epoch.load(Ordering::Acquire);
            let version = shared.state_version.load(Ordering::Acquire);
            match send_on_remote(&shared.remote, &IndexRequest::GetStatus) {
                Ok(IndexResponse::Status(status)) => {
                    let changed = {
                        let _life = shared.lifecycle_lock.lock();
                        if !shared.connected.load(Ordering::Acquire)
                            || shared.state_version.load(Ordering::Acquire) != version
                        {
                            continue;
                        }
                        let mut guard = shared.remote_status.write();
                        let diff = guard.as_ref() != Some(&status);
                        *guard = Some(status);
                        diff
                    };
                    if changed {
                        notify_status(&shared.status_callback);
                    }
                }
                Ok(other) => {
                    warn!("unexpected GetStatus response from indexd: {other:?}");
                    handle_disconnect(&shared, epoch);
                }
                Err(err) => {
                    debug!("indexd health check failed: {err}");
                    handle_disconnect(&shared, epoch);
                }
            }
            wait_or_wake(&shared, shared.poll_interval);
        } else {
            if try_connect_and_sync(&shared) {
                wait_or_wake(&shared, shared.poll_interval);
            } else {
                wait_or_wake(
                    &shared,
                    if check_volumes {
                        shared.poll_interval
                    } else {
                        shared.connect_retry
                    },
                );
            }
        }
    }
}

fn resolved_roots_and_keys(
    roots: &[BoundRoot],
    volumes: &[VolumeDescriptor],
) -> (Vec<PathBuf>, Vec<String>) {
    let (paths, keys): (Vec<_>, Vec<_>) = roots
        .iter()
        .filter_map(|root| {
            let path = root.resolve(volumes)?;
            let key = format!(
                "{}|{}",
                normalize_dir_key(&path.to_string_lossy()),
                root.volume.as_ref()?.key()
            );
            Some((path, key))
        })
        .unzip();
    (dedup_roots(paths), keys)
}

fn merge_pages(
    mut items: Vec<SearchResultItem>,
    counts: CategoryCounts,
    request: &BrowseRequest,
    revision: SearchRevision,
    has_source_next: bool,
) -> BrowsePage {
    items.sort_by_cached_key(|item| (std::cmp::Reverse(item.score), dedup_key(item)));
    let more = has_source_next || items.len() > request.page_size as usize;
    items.truncate(request.page_size as usize);
    let next_cursor = items.last().filter(|_| more).map(|item| BrowseCursor {
        revision,
        category: request.category,
        last_modified_ts: item.score,
        last_path_key: dedup_key(item),
    });
    BrowsePage {
        items,
        counts,
        next_cursor,
        revision,
    }
}

fn roots_request(shared: &ClientShared, roots: &[PathBuf]) -> IndexRequest {
    if let Some(registry) = shared.bound_roots.lock().as_ref() {
        IndexRequest::SetBoundRoots {
            roots: registry
                .roots()
                .iter()
                .map(|root| {
                    let mut dto = crate::ipc_conv::bound_root_to_dto(root);
                    dto.resolved_path = root
                        .resolve(&shared.volumes.read())
                        .map(|path| path.to_string_lossy().into_owned());
                    dto
                })
                .collect(),
        }
    } else {
        IndexRequest::SetRoots {
            roots: roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        }
    }
}

fn resolved_exclusions(shared: &ClientShared, mut config: ExclusionConfig) -> ExclusionConfig {
    let volumes = shared.volumes.read();
    let bindings = shared.bound_exclusions.read();
    for rule in &mut config.rules {
        if let Some((_, root)) = bindings.iter().find(|(id, root)| {
            id == &rule.id
                && normalize_dir_key(&root.configured_path.to_string_lossy())
                    == normalize_dir_key(&rule.pattern)
        }) && let Some(path) = root.resolve(&volumes)
        {
            rule.pattern = path.to_string_lossy().into_owned();
        }
    }
    config
}

// Serialized with user configuration and connection transitions. Reapply exclusions before
// adding any resolved path so the first results from a remounted device use the same rules.
fn reconcile_volumes_locked(shared: &ClientShared, force: bool) -> crate::RootChangeOutcome {
    let (delta, keys) = {
        let mut registry = shared.bound_roots.lock();
        let Some(registry) = registry.as_mut() else {
            return Default::default();
        };
        let volumes = shared.volumes.read();
        let delta = registry.reconcile(&volumes);
        let (_, keys) = resolved_roots_and_keys(registry.roots(), &volumes);
        (delta, keys)
    };
    if !delta.changed && !force {
        return Default::default();
    }
    shared.query_gen.fetch_add(1, Ordering::AcqRel);
    let first = !shared.roots_initialized.swap(true, Ordering::AcqRel);
    let roots = dedup_roots(delta.online_roots);
    let replaced_roots = delta.replaced_roots;
    *shared.last_roots.write() = roots.clone();
    let config = resolved_exclusions(shared, shared.current_config.read().clone());
    if !shared.connected.load(Ordering::Acquire) && !replaced_roots.is_empty() {
        let retained: Vec<_> = roots
            .iter()
            .filter(|path| {
                !replaced_roots.iter().any(|old| {
                    let old = crate::engine::normalize_root_key(old);
                    let path = crate::engine::normalize_root_key(path);
                    crate::engine::is_same_or_descendant(&path, &old)
                        || crate::engine::is_same_or_descendant(&old, &path)
                })
            })
            .cloned()
            .collect();
        shared.local_fallback.apply_roots(retained);
    }
    let outcome = if shared.connected.load(Ordering::Acquire) {
        let req = IndexRequest::SetExclusions {
            config: exclusion_config_to_dto(&config),
        };
        if !matches!(
            send_on_remote(&shared.remote, &req),
            Ok(IndexResponse::ExclusionsApplied(_))
        ) || !matches!(
            send_on_remote(&shared.remote, &roots_request(shared, &roots)),
            Ok(IndexResponse::Ack)
        ) || !refresh_remote_status(shared)
        {
            disconnect_locked(shared);
        }
        crate::RootChangeOutcome {
            changed: delta.changed,
            ..Default::default()
        }
    } else {
        // Remove obsolete paths before a relaxed rule can cause any old roots to be rescanned.
        let _ = shared.local_fallback.apply_exclusion_config(config);
        shared.local_fallback.set_snapshot_volume_keys(keys);
        let outcome = shared.local_fallback.apply_roots(roots.clone());
        if first && !outcome.changed && !roots.is_empty() {
            shared.local_fallback.start_full_scan(roots);
        }
        outcome
    };
    if first || force {
        wake_health(shared);
    }
    crate::RootChangeOutcome {
        changed: outcome.changed || delta.changed,
        ..outcome
    }
}

fn try_connect_and_sync(shared: &ClientShared) -> bool {
    // Only an explicit empty list means “clear the service”. Startup has no list yet.
    if !shared.roots_initialized.load(Ordering::Acquire)
        || shared.stop_flag.load(Ordering::Acquire)
        || shared.apps_store.read().apps_slice().len() > 50_000
    {
        return false;
    }
    let Some(pipe_name) = shared.pipe_name.as_deref() else {
        return false;
    };
    let timeout_ms = u32::try_from(shared.connect_timeout.as_millis()).unwrap_or(u32::MAX);
    let mut stream = match PlatformIpcStream::connect(pipe_name, timeout_ms) {
        Ok(s) => s,
        Err(err) => {
            debug!("failed to connect to indexd pipe {pipe_name:?}: {err}");
            return false;
        }
    };

    let service_version = match send_round_trip(&mut stream, &IndexRequest::Ping) {
        Ok(IndexResponse::Pong {
            protocol_version,
            service_version,
        }) => {
            if protocol_version != PROTOCOL_VERSION {
                warn!(
                    expected = PROTOCOL_VERSION,
                    actual = protocol_version,
                    "indexd protocol version mismatch; staying in fallback mode"
                );
                return false;
            }
            service_version
        }
        Ok(other) => {
            warn!("unexpected Ping response from indexd: {other:?}");
            return false;
        }
        Err(err) => {
            debug!("indexd Ping failed: {err}");
            return false;
        }
    };

    let mut synced = None;
    for _attempt in 0..MAX_HANDSHAKE_SYNC_ATTEMPTS {
        if shared.stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let ver = shared.state_version.load(Ordering::Acquire);
        let cfg = resolved_exclusions(shared, shared.current_config.read().clone());
        let paused = shared.paused.load(Ordering::Acquire);
        let roots = shared.last_roots.read().clone();

        let excl_req = IndexRequest::SetExclusions {
            config: exclusion_config_to_dto(&cfg),
        };
        if !matches!(
            send_round_trip(&mut stream, &excl_req),
            Ok(IndexResponse::ExclusionsApplied(_))
        ) {
            return false;
        }

        if !matches!(
            send_round_trip(&mut stream, &IndexRequest::SetPaused { paused }),
            Ok(IndexResponse::Ack)
        ) {
            return false;
        }

        // Always send SetRoots (even when empty) so stale roots on indexd are cleared on reconnect.
        let request = roots_request(shared, &roots);
        if !matches!(
            send_round_trip(&mut stream, &request),
            Ok(IndexResponse::Ack)
        ) {
            return false;
        }

        let status = match send_round_trip(&mut stream, &IndexRequest::GetStatus) {
            Ok(IndexResponse::Status(status)) => status,
            _ => return false,
        };

        if shared.state_version.load(Ordering::Acquire) == ver {
            synced = Some((ver, status));
            break;
        }
    }

    let Some((committed_ver, status)) = synced else {
        return false;
    };

    if status.is_scanning && shared.local_fallback.stats().file_count > status.file_count {
        return false;
    }

    let committed = {
        let _life = shared.lifecycle_lock.lock();
        let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
        if shared.stop_flag.load(Ordering::Acquire)
            || shared.state_version.load(Ordering::Acquire) != committed_ver
        {
            false
        } else {
            // Stop and clear local_fallback before flipping connected=true so a concurrent
            // disconnect cannot have its newly started fallback scan cancelled, and unused
            // fallback arena heap allocations are reclaimed immediately.
            shared.local_fallback.stop_and_clear_files();
            *shared.remote.lock() = Some(stream);
            *shared.remote_status.write() = Some(status);
            *shared.service_version.write() = Some(service_version);
            shared.connection_epoch.fetch_add(1, Ordering::AcqRel);
            shared.connected.store(true, Ordering::Release);
            true
        }
    };

    if committed {
        notify_status(&shared.status_callback);
    }
    committed
}

fn refresh_remote_status(shared: &ClientShared) -> bool {
    let Ok(IndexResponse::Status(status)) =
        send_on_remote(&shared.remote, &IndexRequest::GetStatus)
    else {
        return false;
    };
    *shared.remote_status.write() = Some(status);
    true
}

fn handle_disconnect(shared: &ClientShared, epoch: u64) -> bool {
    {
        let _life = shared.lifecycle_lock.lock();
        let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
        if !shared.connected.load(Ordering::Acquire)
            || shared.connection_epoch.load(Ordering::Acquire) != epoch
        {
            return false;
        }
        disconnect_locked(shared);
    }
    flush_snapshot_notification(shared);
    notify_status(&shared.status_callback);
    true
}

fn disconnect_locked(shared: &ClientShared) {
    shared.connected.store(false, Ordering::Release);
    *shared.remote.lock() = None;
    *shared.remote_status.write() = None;
    *shared.service_version.write() = None;
    if shared.stop_flag.load(Ordering::Acquire) {
        return;
    }
    let fallback = &shared.local_fallback;
    if let Err(err) = fallback.sync_config_only(resolved_exclusions(
        shared,
        shared.current_config.read().clone(),
    )) {
        warn!("failed to apply exclusion config on disconnect: {err}");
    }
    fallback.sync_paused_only(shared.paused.load(Ordering::Acquire));
    fallback.start_full_scan(shared.last_roots.read().clone());
    wake_health(shared);
}

struct TransitionGuard<'a>(&'a AtomicBool);

impl<'a> TransitionGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn send_on_remote(
    remote: &Mutex<Option<PlatformIpcStream>>,
    req: &IndexRequest,
) -> std::result::Result<IndexResponse, String> {
    let mut guard = remote.lock();
    let Some(stream) = guard.as_mut() else {
        return Err("IPC stream not connected".into());
    };
    send_round_trip(stream, req)
}

fn send_round_trip(
    stream: &mut PlatformIpcStream,
    req: &IndexRequest,
) -> std::result::Result<IndexResponse, String> {
    write_frame(stream, req).map_err(|e| format!("write IPC frame failed: {e}"))?;
    read_frame(stream).map_err(|e| format!("read IPC frame failed: {e}"))
}

fn wait_or_wake(shared: &ClientShared, duration: Duration) {
    let mut woke = shared.wake_flag.lock();
    if !*woke && !shared.stop_flag.load(Ordering::Acquire) {
        let _ = shared.wake_cvar.wait_for(&mut woke, duration);
    }
    *woke = false;
}

fn wake_health(shared: &ClientShared) {
    *shared.wake_flag.lock() = true;
    shared.wake_cvar.notify_all();
}

fn flush_snapshot_notification(shared: &ClientShared) {
    if !shared.in_lifecycle_transition.load(Ordering::Acquire)
        && shared.snapshot_pending.swap(false, Ordering::AcqRel)
        && !shared.connected.load(Ordering::Acquire)
        && !shared.stop_flag.load(Ordering::Acquire)
    {
        notify_status(&shared.snapshot_callback);
    }
}

fn notify_status(callback_slot: &Mutex<Option<StatusCallback>>) {
    let cb = callback_slot.lock().clone();
    if let Some(cb) = cb {
        cb();
    }
}

fn merge_search_results(
    remote_hits: Vec<SearchHitDto>,
    remote_counts: CategoryCountsDto,
    app_hits: Vec<(SearchResultItem, i64)>,
    app_counts: CategoryCounts,
    limit: usize,
) -> (Vec<SearchResultItem>, CategoryCounts) {
    let mut merged_counts = category_counts_from_dto(remote_counts);
    merged_counts.merge(app_counts);

    let mut by_key: HashMap<String, (SearchResultItem, i64)> =
        HashMap::with_capacity(remote_hits.len() + app_hits.len());

    for hit in remote_hits {
        let key = dedup_key(&hit.item);
        let mut item = hit.item;
        let score = hit.score;
        item.score = score;
        match by_key.get_mut(&key) {
            Some((existing_item, existing_score)) => {
                if score > *existing_score {
                    dec_category(&mut merged_counts, item_category(existing_item));
                    *existing_score = score;
                    *existing_item = item;
                } else {
                    dec_category(&mut merged_counts, item_category(&item));
                }
            }
            None => {
                by_key.insert(key, (item, score));
            }
        }
    }

    for (mut app_item, app_score) in app_hits {
        let key = dedup_key(&app_item);
        match by_key.get_mut(&key) {
            Some((existing_item, existing_score)) => {
                // Keep app metadata and the higher score; decrement the discarded remote hit.
                dec_category(&mut merged_counts, item_category(existing_item));
                let best_score = app_score.max(*existing_score);
                app_item.score = best_score;
                *existing_item = app_item;
                *existing_score = best_score;
            }
            None => {
                app_item.score = app_score;
                by_key.insert(key, (app_item, app_score));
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

    let items = merged.into_iter().map(|(item, _)| item).collect();
    (items, merged_counts)
}

fn dedup_key(item: &SearchResultItem) -> String {
    if let Some(entry) = item.file_entry.as_ref() {
        normalize_dir_key(&entry.path)
    } else {
        normalize_dir_key(&item.id)
    }
}

fn item_category(item: &SearchResultItem) -> Option<FileCategory> {
    item.file_entry.as_ref().map(|e| e.category)
}

fn dec_category(counts: &mut CategoryCounts, category: Option<FileCategory>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_startup_distinguishes_unconfigured_and_explicit_empty_roots() {
        let engine = HybridIndexEngine::new(ExclusionConfig::default(), None).unwrap();
        engine.set_paused(true);
        assert!(!engine.shared.roots_initialized.load(Ordering::Acquire));
        engine.start_full_scan(Vec::new());
        assert!(engine.shared.roots_initialized.load(Ordering::Acquire));
        // The health thread can consume the wake immediately.
    }

    #[test]
    fn dropping_hybrid_releases_forwarder_and_snapshot_callback() {
        let engine = HybridIndexEngine::new(ExclusionConfig::default(), None).unwrap();
        let shared = Arc::downgrade(&engine.shared);
        let marker = Arc::new(());
        let weak = Arc::downgrade(&marker);
        engine.set_snapshot_callback(Arc::new(move || {
            let _ = &marker;
        }));
        drop(engine);
        assert!(shared.upgrade().is_none());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn stopped_engine_ignores_late_disconnect_and_scan_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = HybridIndexEngine::new(ExclusionConfig::default(), None).unwrap();
        engine.simulate_connected_paused_for_test(vec![tmp.path().to_owned()]);
        engine.stop();
        assert!(!engine.trigger_disconnect_for_test());
        engine.start_full_scan(vec![tmp.path().to_owned()]);
        engine.set_paused(false);
        assert!(engine.is_paused());
        assert!(!engine.stats().is_scanning);
        assert!(
            engine
                .search(
                    "",
                    FileCategory::All,
                    5,
                    &HashMap::new(),
                    engine.next_query_gen()
                )
                .is_none()
        );
    }
}
