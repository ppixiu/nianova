//! Hybrid IPC client state machine connecting to `nianova-indexd` with automatic local fallback.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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
const TIMESTAMP_STATUS_NOTIFY_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(300);
const VOLUME_SAFETY_PROBE_INTERVAL: Duration = Duration::from_secs(600);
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
    connect_lock: Mutex<()>,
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
    ui_active: AtomicBool,
    volumes_dirty: AtomicBool,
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
            connect_lock: Mutex::new(()),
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
            ui_active: AtomicBool::new(false),
            volumes_dirty: AtomicBool::new(true),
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

    /// Streams a dirty local fallback snapshot into `write` (no-op in service mode).
    pub fn persist_snapshot_stream(
        &self,
        write: impl FnOnce(&mut dyn FnMut(&mut dyn Write) -> Result<bool>) -> Result<()>,
        delete_stale: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.shared.connected.load(Ordering::Acquire) {
            return Ok(());
        }
        self.shared
            .local_fallback
            .persist_snapshot_stream(write, delete_stale)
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
        self.load_snapshot_reader(bytes, expected_roots)
    }

    /// Streams and hydrates a snapshot from `reader` when disconnected from `nianova-indexd`.
    pub fn load_snapshot_reader<R: Read>(
        &self,
        reader: R,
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
                .load_snapshot_reader(reader, expected_roots)?;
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
        self.shared.local_fallback.set_volume_descriptors(observed);
        let (paths, keys) = resolved_roots_and_keys(roots, observed);
        self.shared.local_fallback.set_snapshot_volume_keys(keys);
        paths
    }

    /// Probes `nianova-indexd` synchronously using the configured short connect timeout during
    /// startup. On success (`true`), bound roots, resolved exclusions, and pause state are synced
    /// to the service and local fallback stays empty so callers can skip loading the fallback
    /// snapshot.
    ///
    /// Returns `false` without committing initial root state when no pipe is configured, the engine
    /// is stopped, or the service cannot be reached / handshaken: if roots were not initialized
    /// before this call, the tentative `bound_roots` / `last_roots` / `roots_initialized` writes are
    /// rolled back and `health_loop` is not woken, leaving the caller's subsequent fallback
    /// initialization (`prepare_bound_snapshot` -> `load_snapshot_bytes` -> `apply_bound_roots`)
    /// to run with `first == true` so watchers, refresh scans, and `wake_health` start normally.
    pub fn try_connect_initial_bound_roots(
        &self,
        bound_roots: Vec<BoundRoot>,
        observed: &[VolumeDescriptor],
    ) -> bool {
        let shared = &self.shared;
        if shared.pipe_name.is_none() || shared.stop_flag.load(Ordering::Acquire) {
            return false;
        }
        // Serialize with background health-loop connection attempts across both root
        // publication and handshake so concurrent probes cannot open duplicate connections.
        let _connect = shared.connect_lock.lock();
        if shared.connected.load(Ordering::Acquire) {
            return true;
        }
        let roots_initialized_before = shared.roots_initialized.load(Ordering::Acquire);
        let initialized = self.transition(|shared| {
            *shared.volumes.write() = observed.to_vec();
            let (online_roots, keys) = {
                let mut guard = shared.bound_roots.lock();
                let registry = guard.get_or_insert_with(VolumeRegistry::default);
                registry.replace(bound_roots);
                let volumes = shared.volumes.read();
                let delta = registry.reconcile(&volumes);
                let (_, keys) = resolved_roots_and_keys(registry.roots(), &volumes);
                (delta.online_roots, keys)
            };
            *shared.last_roots.write() = dedup_roots(online_roots);
            shared.roots_initialized.store(true, Ordering::Release);
            shared.local_fallback.set_snapshot_volume_keys(keys);
        });
        if initialized.is_some()
            && !shared.stop_flag.load(Ordering::Acquire)
            && try_connect_and_sync_serialized(shared, Some(shared.connect_timeout))
        {
            return true;
        }
        if !roots_initialized_before && !shared.connected.load(Ordering::Acquire) {
            let _life = shared.lifecycle_lock.lock();
            let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
            if !shared.connected.load(Ordering::Acquire) {
                shared.roots_initialized.store(false, Ordering::Release);
                *shared.bound_roots.lock() = None;
                shared.last_roots.write().clear();
            }
        }
        false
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
            shared
                .local_fallback
                .set_volume_descriptors(&shared.volumes.read());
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
        if !self.shared.connected.load(Ordering::Acquire) {
            self.shared.local_fallback.set_launcher_apps(apps);
        }
        if self.shared.connected.load(Ordering::Acquire) {
            let epoch = self.shared.connection_epoch.load(Ordering::Acquire);
            let paths = self.catalog_paths();
            let ok = paths.len() <= 50_000
                && matches!(
                    send_on_remote(
                        &self.shared.remote,
                        &IndexRequest::SetAppCatalogPaths { paths }
                    ),
                    Ok(IndexResponse::Ack)
                );
            if !ok {
                handle_disconnect(&self.shared, epoch);
                return;
            }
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

    /// Returns the mounted volume descriptors already observed by the health loop.
    pub fn observed_volumes(&self) -> Vec<VolumeDescriptor> {
        self.shared.volumes.read().clone()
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

    /// Marks mounted volumes dirty (e.g. `WM_DEVICECHANGE`) and wakes `health_loop` immediately.
    pub fn notify_volumes_changed(&self) {
        self.shared.volumes_dirty.store(true, Ordering::Release);
        wake_health(&self.shared);
    }

    /// Marks whether interactive UI windows are active; `false -> true` wakes `health_loop` at once.
    pub fn set_ui_active(&self, active: bool) {
        if self.shared.ui_active.swap(active, Ordering::AcqRel) != active && active {
            wake_health(&self.shared);
        }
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
                .search_ranked_page(request, &self.shared.query_gen, generation)
                .ok_or(BrowseError::Cancelled)?;
            if client != self.search_revision() {
                return Err(BrowseError::CursorInvalid);
            }
            return Ok(finish_ranked_page(items, request, revision));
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
            context: ranking_context_to_dto(&request.context),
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
                .search_ranked_with_scores(
                    &request.query,
                    request.category,
                    request.limit,
                    &request.context,
                    &HashSet::new(),
                    &self.shared.query_gen,
                    generation,
                )
                .map(|(rows, counts)| (rows.into_iter().map(|(item, _)| item).collect(), counts));
        }
        let (app_rows, app_counts) = ranked(&self.shared.apps_store.read())?;
        match self.request_search(
            IndexRequest::RankedQuery {
                request_id: generation,
                query: request.query.clone(),
                category: request.category,
                limit: request.limit,
                context: ranking_context_to_dto(&request.context),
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
            return self.shared.local_fallback.quick_recommendations(
                category,
                context,
                &self.shared.query_gen,
                generation,
            );
        }
        let rev = self.search_revision();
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
                context: ranking_context_to_dto(context),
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
            return self.shared.local_fallback.browse_page(
                request,
                self.search_revision(),
                &self.shared.query_gen,
                generation,
            );
        }
        if request.cursor.as_ref().is_some_and(|cursor| {
            cursor.revision.session != revision.session
                || cursor.revision.apps != revision.apps
                || cursor.revision.volumes != revision.volumes
        }) {
            return Err(BrowseError::CursorInvalid);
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

    /// Sets the local fallback mmap v5 directory and immediately hydrates matching cache.
    pub fn set_mmap_dir(&self, dir: PathBuf) {
        self.set_mmap_dir_with_roots(dir, &[]);
    }

    pub fn set_mmap_dir_with_roots(&self, dir: PathBuf, expected_roots: &[PathBuf]) {
        self.shared
            .local_fallback
            .set_mmap_dir_with_roots(dir, expected_roots);
        self.shared.state_version.fetch_add(1, Ordering::AcqRel);
        notify_status(&self.shared.status_callback);
    }

    pub fn is_mmap_active(&self) -> bool {
        self.shared.local_fallback.is_mmap_active()
    }

    /// Releases local fallback idle memory (unmaps mmap base or drops `FileLookup`).
    pub fn release_idle_memory(&self) {
        self.shared.local_fallback.release_idle_memory();
    }

    /// Returns `true` when currently connected to `nianova-indexd` over IPC.
    pub fn is_service_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    /// Updates local fallback volume medium descriptors for HDD seek throttling.
    pub fn set_volume_descriptors(&self, volumes: &[VolumeDescriptor]) {
        self.shared.local_fallback.set_volume_descriptors(volumes);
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
    let mut last_volume_probe: Option<Instant> = None;
    let mut last_status_notify: Option<(Instant, i64)> = None;
    while !shared.stop_flag.load(Ordering::Acquire) {
        let check_volumes = shared.bound_roots.lock().is_some();
        if check_volumes {
            let should_probe_volumes = shared.volumes_dirty.swap(false, Ordering::AcqRel)
                || shared.poll_interval < DEFAULT_POLL_INTERVAL
                || last_volume_probe.is_none_or(|t| t.elapsed() >= VOLUME_SAFETY_PROBE_INTERVAL);
            if should_probe_volumes {
                let probed = shared.volume_backend.volumes();
                last_volume_probe = Some(Instant::now());
                if let Ok(observed) = probed {
                    let changed = {
                        let _life = shared.lifecycle_lock.lock();
                        let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
                        let volumes_changed = {
                            let mut volumes = shared.volumes.write();
                            let changed = *volumes != observed;
                            volumes.clone_from(&observed);
                            changed
                        };
                        shared.local_fallback.set_volume_descriptors(&observed);
                        let outcome = reconcile_volumes_locked(&shared, false);
                        if outcome.changed {
                            shared.state_version.fetch_add(1, Ordering::AcqRel);
                        }
                        outcome.changed || volumes_changed
                    };
                    if changed {
                        flush_snapshot_notification(&shared);
                        notify_status(&shared.status_callback);
                    }
                }
            }
        }
        let is_active = || {
            shared.ui_active.load(Ordering::Acquire)
                || shared
                    .remote_status
                    .read()
                    .as_ref()
                    .is_some_and(|status| status.is_scanning)
                || shared.local_fallback.stats().is_scanning
        };
        let normal_intervals = shared.poll_interval >= DEFAULT_POLL_INTERVAL;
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
                        let meaningful_change = guard.as_ref().is_none_or(|previous| {
                            previous.mode != status.mode
                                || previous.file_count != status.file_count
                                || previous.dir_count != status.dir_count
                                || previous.is_paused != status.is_paused
                                || previous.is_scanning != status.is_scanning
                                || previous.volumes != status.volumes
                                || previous.service_version != status.service_version
                                || previous.offline_roots != status.offline_roots
                                || previous.volume_epoch != status.volume_epoch
                        });
                        let timestamp_due = last_status_notify.is_none_or(|(time, timestamp)| {
                            timestamp != status.last_updated_ts
                                && time.elapsed() >= TIMESTAMP_STATUS_NOTIFY_INTERVAL
                        });
                        let diff = meaningful_change || timestamp_due;
                        if diff {
                            last_status_notify = Some((Instant::now(), status.last_updated_ts));
                        }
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
            let connected_now = shared.connected.load(Ordering::Acquire);
            let wait = if connected_now {
                if normal_intervals && !is_active() {
                    IDLE_POLL_INTERVAL
                } else {
                    shared.poll_interval
                }
            } else if normal_intervals && !is_active() {
                shared.connect_retry.max(IDLE_POLL_INTERVAL)
            } else {
                shared.poll_interval
            };
            wait_or_wake(&shared, wait);
        } else {
            if try_connect_and_sync(&shared) {
                wait_or_wake(&shared, shared.poll_interval);
            } else {
                let wait = if normal_intervals && !is_active() {
                    shared.connect_retry.max(IDLE_POLL_INTERVAL)
                } else if check_volumes {
                    shared.poll_interval
                } else {
                    shared.connect_retry
                };
                wait_or_wake(&shared, wait);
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
        if first
            && !outcome.changed
            && !outcome.pending
            && !roots.is_empty()
            && !shared.local_fallback.is_mmap_active()
        {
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
    let _connect = shared.connect_lock.lock();
    try_connect_and_sync_serialized(shared, None)
}

fn try_connect_and_sync_serialized(
    shared: &ClientShared,
    handshake_io_timeout: Option<Duration>,
) -> bool {
    if shared.connected.load(Ordering::Acquire) {
        return true;
    }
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
    if let Some(timeout) = handshake_io_timeout {
        let _ = stream.set_io_timeout(Some(timeout));
    }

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
        let apps_rev = shared.apps_revision.load(Ordering::Acquire);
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

        let app_paths: Vec<String> = {
            let apps = shared.apps_store.read();
            if apps.apps_slice().len() > 50_000 {
                return false;
            }
            apps.apps_slice()
                .iter()
                .filter_map(|app| app.file().map(|entry| normalize_dir_key(&entry.path)))
                .collect()
        };
        if !matches!(
            send_round_trip(
                &mut stream,
                &IndexRequest::SetAppCatalogPaths { paths: app_paths }
            ),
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

        if shared.state_version.load(Ordering::Acquire) == ver
            && shared.apps_revision.load(Ordering::Acquire) == apps_rev
        {
            synced = Some((ver, apps_rev, status));
            break;
        }
    }

    let Some((committed_ver, committed_apps_rev, status)) = synced else {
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
            || shared.apps_revision.load(Ordering::Acquire) != committed_apps_rev
        {
            false
        } else {
            // Stop and clear local_fallback before flipping connected=true so a concurrent
            // disconnect cannot have its newly started fallback scan cancelled, and unused
            // fallback arena heap allocations are reclaimed immediately.
            shared.local_fallback.stop_and_clear_files();
            shared.local_fallback.set_launcher_apps(Vec::new());
            if handshake_io_timeout.is_some() {
                let _ = stream.set_io_timeout(Some(nianova_platform::ipc::DEFAULT_IPC_IO_TIMEOUT));
            }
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
    // Service mode keeps launcher apps solely in `apps_store`; restore them for local queries.
    fallback.set_launcher_apps(shared.apps_store.read().apps_slice().to_vec());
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

    #[test]
    fn idle_health_intervals_match_expected_backoff() {
        assert_eq!(IDLE_POLL_INTERVAL, Duration::from_secs(300));
        assert_eq!(VOLUME_SAFETY_PROBE_INTERVAL, Duration::from_secs(600));
        assert!(IDLE_POLL_INTERVAL < Duration::from_secs(600));
    }
}

#[cfg(test)]
mod phase_m1_client_tests {
    use super::*;
    use crate::exclusion::{ExclusionRule, ExclusionRuleKind};
    use nianova_ipc::{BoundRootDto, ExclusionConfigDto, IndexModeDto, IpcFrameError, RuleDiffDto};
    use nianova_platform::PlatformIpcListener;
    use std::io::ErrorKind;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    struct MockState {
        exclusions: Mutex<Vec<ExclusionConfigDto>>,
        paused: Mutex<Vec<bool>>,
        bound_roots: Mutex<Vec<Vec<BoundRootDto>>>,
        paused_now: AtomicBool,
        app_catalogs: Mutex<Vec<Vec<String>>>,
        reject_catalog: AtomicBool,
        get_status_calls: AtomicUsize,
        file_count: AtomicUsize,
        last_updated_ts: std::sync::atomic::AtomicI64,
    }

    struct MockServer {
        pipe_name: String,
        stop: Arc<AtomicBool>,
        drop_clients: Arc<AtomicBool>,
        state: Arc<MockState>,
        accept_thread: Mutex<Option<JoinHandle<()>>>,
    }

    fn unique_pipe(tag: &str) -> String {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        format!(
            "nianova.m1a.test.{}.{}.{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    impl MockServer {
        fn start(tag: &str) -> Self {
            let pipe_name = unique_pipe(tag);
            let listener = PlatformIpcListener::bind(&pipe_name, None).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let drop_clients = Arc::new(AtomicBool::new(false));
            let state = Arc::new(MockState {
                exclusions: Mutex::new(Vec::new()),
                paused: Mutex::new(Vec::new()),
                bound_roots: Mutex::new(Vec::new()),
                paused_now: AtomicBool::new(false),
                app_catalogs: Mutex::new(Vec::new()),
                reject_catalog: AtomicBool::new(false),
                get_status_calls: AtomicUsize::new(0),
                file_count: AtomicUsize::new(0),
                last_updated_ts: std::sync::atomic::AtomicI64::new(0),
            });
            let thread_stop = Arc::clone(&stop);
            let thread_drop = Arc::clone(&drop_clients);
            let thread_state = Arc::clone(&state);
            let handle = std::thread::Builder::new()
                .name("m1a-mock-accept".into())
                .spawn(move || {
                    while !thread_stop.load(Ordering::Acquire) {
                        let Ok(stream) = listener.accept() else {
                            if thread_stop.load(Ordering::Acquire) {
                                break;
                            }
                            continue;
                        };
                        if thread_stop.load(Ordering::Acquire)
                            || thread_drop.load(Ordering::Acquire)
                        {
                            drop(stream);
                            break;
                        }
                        let h_stop = Arc::clone(&thread_stop);
                        let h_drop = Arc::clone(&thread_drop);
                        let h_state = Arc::clone(&thread_state);
                        std::thread::spawn(move || {
                            Self::serve_client(stream, h_stop, h_drop, h_state);
                        });
                    }
                })
                .unwrap();
            Self {
                pipe_name,
                stop,
                drop_clients,
                state,
                accept_thread: Mutex::new(Some(handle)),
            }
        }

        fn serve_client(
            mut stream: PlatformIpcStream,
            stop: Arc<AtomicBool>,
            drop_clients: Arc<AtomicBool>,
            state: Arc<MockState>,
        ) {
            let _ = stream.set_io_timeout(Some(Duration::from_millis(150)));
            loop {
                if stop.load(Ordering::Acquire) || drop_clients.load(Ordering::Acquire) {
                    return;
                }
                let req: IndexRequest = match read_frame(&mut stream) {
                    Ok(req) => req,
                    Err(IpcFrameError::Io(ref e))
                        if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock =>
                    {
                        continue;
                    }
                    Err(_) => return,
                };
                if stop.load(Ordering::Acquire) || drop_clients.load(Ordering::Acquire) {
                    return;
                }
                if matches!(req, IndexRequest::GetStatus) {
                    state.get_status_calls.fetch_add(1, Ordering::Relaxed);
                }
                let resp = match req {
                    IndexRequest::Ping => IndexResponse::Pong {
                        protocol_version: PROTOCOL_VERSION,
                        service_version: "m1a-mock".into(),
                    },
                    IndexRequest::SetExclusions { config } => {
                        state.exclusions.lock().push(config);
                        IndexResponse::ExclusionsApplied(RuleDiffDto {
                            has_additions: false,
                            has_removals: false,
                            needs_full_rescan: false,
                            removed_dirs: Vec::new(),
                            newly_excluded_count: 0,
                        })
                    }
                    IndexRequest::SetPaused { paused } => {
                        state.paused_now.store(paused, Ordering::Release);
                        state.paused.lock().push(paused);
                        IndexResponse::Ack
                    }
                    IndexRequest::SetBoundRoots { roots } => {
                        state.bound_roots.lock().push(roots);
                        IndexResponse::Ack
                    }
                    IndexRequest::SetRoots { .. } => IndexResponse::Ack,
                    IndexRequest::SetAppCatalogPaths { paths } => {
                        if state.reject_catalog.load(Ordering::Acquire) {
                            IndexResponse::Error {
                                code: "invalid_app_catalog_paths".into(),
                                message: "mock catalog rejection".into(),
                            }
                        } else {
                            state.app_catalogs.lock().push(paths);
                            IndexResponse::Ack
                        }
                    }
                    _ => {
                        let paused = state.paused_now.load(Ordering::Acquire);
                        IndexResponse::Status(IndexStatusDto {
                            mode: if paused {
                                IndexModeDto::Paused
                            } else {
                                IndexModeDto::ServiceConnected
                            },
                            file_count: state.file_count.load(Ordering::Acquire),
                            dir_count: 0,
                            last_updated_ts: state.last_updated_ts.load(Ordering::Acquire),
                            is_paused: paused,
                            is_scanning: false,
                            volumes: Vec::new(),
                            service_version: "m1a-mock".into(),
                            offline_roots: 0,
                            volume_epoch: 1,
                        })
                    }
                };
                if write_frame(&mut stream, &resp).is_err() {
                    return;
                }
            }
        }

        fn kill(&self) {
            self.drop_clients.store(true, Ordering::Release);
            self.stop.store(true, Ordering::Release);
            let _ = PlatformIpcStream::connect(&self.pipe_name, 300);
            if let Some(handle) = self.accept_thread.lock().take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.kill();
        }
    }

    struct StaticVolumes(Vec<VolumeDescriptor>);

    impl VolumeBackend for StaticVolumes {
        fn volumes(&self) -> std::io::Result<Vec<VolumeDescriptor>> {
            Ok(self.0.clone())
        }
    }

    fn custom_config() -> ExclusionConfig {
        ExclusionConfig {
            rules: vec![ExclusionRule {
                id: "m1a-excl".into(),
                kind: ExclusionRuleKind::Extension,
                pattern: "log".into(),
                enabled: true,
                source_pack: None,
            }],
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        }
    }

    fn make_engine(
        cfg: ExclusionConfig,
        pipe: Option<String>,
        volumes: Vec<VolumeDescriptor>,
    ) -> HybridIndexEngine {
        HybridIndexEngine::with_volume_backend(
            cfg,
            pipe,
            Duration::from_millis(80),
            Duration::from_millis(60),
            Duration::from_millis(200),
            Arc::new(StaticVolumes(volumes)),
        )
        .unwrap()
    }

    fn fallback_has_file(engine: &HybridIndexEngine, title: &str) -> bool {
        engine
            .shared
            .local_fallback
            .search(
                title,
                FileCategory::All,
                20,
                &HashMap::new(),
                engine.shared.local_fallback.next_query_gen(),
            )
            .is_some_and(|(hits, _)| hits.iter().any(|h| h.title == title))
    }

    struct CountingVolumes {
        probes: Arc<AtomicUsize>,
    }

    impl VolumeBackend for CountingVolumes {
        fn volumes(&self) -> std::io::Result<Vec<VolumeDescriptor>> {
            self.probes.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }
    }

    #[test]
    fn health_loop_event_wake_and_ui_active_backoff() {
        let probes = Arc::new(AtomicUsize::new(0));
        let server = MockServer::start("stage2-health");
        let engine = HybridIndexEngine::with_volume_backend(
            custom_config(),
            Some(server.pipe_name.clone()),
            Duration::from_secs(30),
            DEFAULT_POLL_INTERVAL,
            Duration::from_millis(200),
            Arc::new(CountingVolumes {
                probes: Arc::clone(&probes),
            }),
        )
        .unwrap();
        engine.apply_bound_roots(Vec::new());

        let deadline = Instant::now() + Duration::from_secs(8);
        while !engine.shared.connected.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "engine did not connect to mock");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let initial connect handshake and first volume probe settle into the idle 30s sleep.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!engine.shared.volumes_dirty.load(Ordering::Acquire));

        // While idle (ui_active=false, not scanning), health loop backs off to 30s (not 2s poll):
        // neither GetStatus nor volume safety probes run within > 2s.
        let status_idle = server.state.get_status_calls.load(Ordering::Relaxed);
        let probes_idle = probes.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(2300));
        assert_eq!(
            server.state.get_status_calls.load(Ordering::Relaxed),
            status_idle,
            "idle health loop must back off beyond poll_interval"
        );
        assert_eq!(
            probes.load(Ordering::Relaxed),
            probes_idle,
            "volume safety probe must not run on every 2s tick"
        );

        // notify_volumes_changed marks dirty and wakes health_loop immediately (not after 30s).
        let wake_start = Instant::now();
        engine.notify_volumes_changed();
        while probes.load(Ordering::Relaxed) == probes_idle {
            assert!(
                wake_start.elapsed() < Duration::from_secs(2),
                "notify_volumes_changed did not wake volume probe promptly"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!engine.shared.volumes_dirty.load(Ordering::Acquire));

        // set_ui_active(true) transitions false->true, wakes health_loop immediately, and uses 2s poll.
        engine.set_ui_active(true);
        assert!(engine.shared.ui_active.load(Ordering::Acquire));
        let status_before_active = server.state.get_status_calls.load(Ordering::Relaxed);
        let active_deadline = Instant::now() + Duration::from_secs(1);
        while server.state.get_status_calls.load(Ordering::Relaxed) == status_before_active {
            assert!(
                Instant::now() < active_deadline,
                "set_ui_active(true) did not promptly wake health_loop"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // set_ui_active(true) repeated is a no-op; false clears flag without forcing another wake.
        engine.set_ui_active(true);
        assert!(engine.shared.ui_active.load(Ordering::Acquire));
        engine.set_ui_active(false);
        assert!(!engine.shared.ui_active.load(Ordering::Acquire));

        engine.stop();
    }

    #[test]
    fn health_loop_caches_timestamps_before_notifying_and_passes_count_changes() {
        let server = MockServer::start("timestamp-throttle");
        let engine = make_engine(custom_config(), Some(server.pipe_name.clone()), Vec::new());
        let (notify_tx, notify_rx) = std::sync::mpsc::channel();
        engine.set_status_callback(Arc::new(move || {
            let _ = notify_tx.send(());
        }));
        engine.apply_bound_roots(Vec::new());
        let wait = |description: &str, condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !condition() {
                assert!(Instant::now() < deadline, "waiting for {description}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait("mock connection", &|| {
            engine.shared.connected.load(Ordering::Acquire)
        });

        server.state.file_count.store(1, Ordering::Release);
        wait("first file count", &|| engine.stats().file_count == 1);
        std::thread::sleep(Duration::from_millis(150));
        let _ = notify_rx.try_iter().count();
        for ts in [101, 102] {
            server.state.last_updated_ts.store(ts, Ordering::Release);
            wait("timestamp-only status", &|| {
                engine.stats().last_updated_ts == ts
            });
            assert!(matches!(
                notify_rx.recv_timeout(Duration::from_millis(120)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
        }
        server.state.file_count.store(2, Ordering::Release);
        notify_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(engine.stats().file_count, 2);

        server.state.last_updated_ts.store(103, Ordering::Release);
        wait("final timestamp-only status", &|| {
            engine.stats().last_updated_ts == 103
        });
        assert!(matches!(
            notify_rx.recv_timeout(Duration::from_millis(120)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        notify_rx.recv_timeout(Duration::from_secs(6)).unwrap();
        assert_eq!(engine.stats().last_updated_ts, 103);
        engine.stop();
    }

    #[test]
    fn m1a_online_probe_syncs_roots_exclusions_pause_and_keeps_fallback_empty() {
        let tmp = TempDir::new().unwrap();
        let root_path = tmp.path().to_path_buf();
        std::fs::create_dir_all(root_path.join("sub")).unwrap();
        std::fs::write(root_path.join("should_not_be_scanned.txt"), b"x").unwrap();
        std::fs::write(root_path.join("sub/nested.txt"), b"x").unwrap();

        let volumes = PlatformVolumes.volumes().unwrap();
        let bound_roots = vec![BoundRoot::bind(root_path.clone(), &volumes)];
        assert!(bound_roots[0].resolve(&volumes).is_some());

        let server = MockServer::start("online");
        let engine = make_engine(
            custom_config(),
            Some(server.pipe_name.clone()),
            volumes.clone(),
        );
        engine.set_paused(true);
        assert!(engine.try_connect_initial_bound_roots(bound_roots.clone(), &volumes));

        assert!(engine.shared.connected.load(Ordering::Acquire));
        assert_eq!(engine.shared.local_fallback.stats().file_count, 0);
        assert_eq!(engine.shared.local_fallback.stats().dir_count, 0);
        assert!(engine.shared.roots_initialized.load(Ordering::Acquire));
        assert!(engine.shared.last_roots.read().contains(&root_path));

        let excl = server.state.exclusions.lock().last().cloned();
        assert!(
            excl.as_ref()
                .is_some_and(|c| c.rules.iter().any(|r| r.pattern == "log"))
        );
        assert_eq!(server.state.paused.lock().last().copied(), Some(true));
        let seen_roots = server.state.bound_roots.lock().last().cloned();
        let expected_resolved = root_path.to_string_lossy().into_owned();
        assert!(seen_roots.as_ref().is_some_and(|roots| {
            roots.len() == 1
                && roots[0].resolved_path.as_deref() == Some(expected_resolved.as_str())
        }));

        engine.stop();
        drop(engine);
        server.kill();
    }

    #[test]
    fn m1a_offline_probe_rollback_then_snapshot_and_watcher_updates() {
        let tmp = TempDir::new().unwrap();
        let root_path = tmp.path().to_path_buf();
        std::fs::write(root_path.join("preexisting_snapshot.txt"), b"hello").unwrap();
        std::fs::write(root_path.join("second_existing.md"), b"world").unwrap();

        let volumes = PlatformVolumes.volumes().unwrap();
        let bound_roots = vec![BoundRoot::bind(root_path.clone(), &volumes)];
        let offline_pipe = unique_pipe("offline_absent");
        let engine = make_engine(custom_config(), Some(offline_pipe), volumes.clone());

        assert!(!engine.try_connect_initial_bound_roots(bound_roots.clone(), &volumes));
        assert!(!engine.shared.roots_initialized.load(Ordering::Acquire));
        assert!(engine.shared.bound_roots.lock().is_none());
        assert!(engine.shared.last_roots.read().is_empty());
        assert_eq!(engine.shared.local_fallback.stats().file_count, 0);

        // Produce a valid matching snapshot via an isolated donor local fallback engine.
        let (roots_expected, keys) = resolved_roots_and_keys(&bound_roots, &volumes);
        let roots = engine.prepare_bound_snapshot(&bound_roots, &volumes);
        assert_eq!(roots, roots_expected);
        let donor = FallbackIndexEngine::new(custom_config()).unwrap();
        donor.set_snapshot_volume_keys(keys);
        donor.start_full_scan(roots.clone());
        let donor_deadline = std::time::Instant::now() + Duration::from_secs(10);
        while donor.stats().is_scanning || donor.stats().file_count < 2 {
            assert!(
                std::time::Instant::now() < donor_deadline,
                "donor scan timed out"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let bytes = donor
            .export_snapshot_bytes()
            .unwrap()
            .expect("snapshot bytes");
        donor.stop();

        let loaded = engine.load_snapshot_bytes(&bytes, &roots).unwrap();
        assert!(
            matches!(loaded, SnapshotLoadStatus::Loaded { file_count: 2, .. }),
            "expected Loaded snapshot after clean rollback, got {loaded:?}"
        );
        engine.apply_bound_roots(bound_roots);

        // Wait for initial watcher setup / follow-up scan to settle.
        let settle_deadline = std::time::Instant::now() + Duration::from_secs(8);
        while engine.shared.local_fallback.stats().is_scanning {
            assert!(
                std::time::Instant::now() < settle_deadline,
                "local fallback scan did not settle"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Watcher must capture brand-new file creation after the rollback path.
        std::fs::write(root_path.join("watcher_new_after_rollback.txt"), b"new").unwrap();
        let sub = root_path.join("watch_new_dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("watcher_nested_created.txt"), b"nested").unwrap();

        let watch_deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let got_root = fallback_has_file(&engine, "watcher_new_after_rollback.txt");
            let got_nested = fallback_has_file(&engine, "watcher_nested_created.txt");
            if got_root && got_nested {
                break;
            }
            assert!(
                std::time::Instant::now() < watch_deadline,
                "watcher failed to capture files after offline probe rollback: root={got_root}, nested={got_nested}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        engine.stop();
        drop(engine);
    }

    #[test]
    fn m1a_connected_probe_then_server_drop_falls_back_to_local_scan() {
        let tmp = TempDir::new().unwrap();
        let root_path = tmp.path().to_path_buf();
        std::fs::write(root_path.join("present_at_disconnect.txt"), b"disk").unwrap();

        let volumes = PlatformVolumes.volumes().unwrap();
        let bound_roots = vec![BoundRoot::bind(root_path.clone(), &volumes)];
        let server = MockServer::start("drop");
        let engine = make_engine(
            custom_config(),
            Some(server.pipe_name.clone()),
            volumes.clone(),
        );
        assert!(engine.try_connect_initial_bound_roots(bound_roots, &volumes));
        assert_eq!(engine.shared.local_fallback.stats().file_count, 0);

        // Kill the mock service entirely: existing connections drop and pipe disappears.
        server.kill();

        // Client must auto-disconnect and start local scan (watcher active).
        std::fs::write(root_path.join("created_after_server_drop.txt"), b"after").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let stats = engine.stats();
            if stats.mode == IndexMode::FallbackDirIndex
                && fallback_has_file(&engine, "present_at_disconnect.txt")
                && fallback_has_file(&engine, "created_after_server_drop.txt")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "did not fall back to local scan after server drop: mode={:?}, file_count={}",
                stats.mode,
                stats.file_count
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        engine.stop();
        drop(engine);
    }

    fn m2_app_entry(path: &str, name: &str) -> FileEntry {
        FileEntry {
            id: 0,
            name: name.to_owned(),
            path: path.to_owned(),
            parent_dir: Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            extension: "exe".into(),
            category: FileCategory::App,
            size_bytes: 0,
            modified_ts: 1_700_000_000,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn m2_4_client_handshake_and_live_push_set_app_catalog_paths() {
        assert_eq!(PROTOCOL_VERSION, 6);
        assert_eq!(nianova_ipc::DEFAULT_PIPE_NAME, "nookloom.nianova.indexd.v6");

        let tmp = TempDir::new().unwrap();
        let root_path = tmp.path().to_path_buf();
        let volumes = PlatformVolumes.volumes().unwrap();
        let bound_roots = vec![BoundRoot::bind(root_path, &volumes)];
        let server = MockServer::start("m2_catalog_sync");
        let engine = make_engine(
            custom_config(),
            Some(server.pipe_name.clone()),
            volumes.clone(),
        );

        let e1 = m2_app_entry(r"D:\Apps\AlphaTool.exe", "AlphaTool.exe");
        let e2 = m2_app_entry(r"D:\Apps\BetaTool.exe", "BetaTool.exe");
        engine.set_apps(vec![e1.clone()]);
        assert!(
            server.state.app_catalogs.lock().is_empty(),
            "offline set_apps must not push to service"
        );

        assert!(engine.try_connect_initial_bound_roots(bound_roots.clone(), &volumes));
        assert!(engine.shared.connected.load(Ordering::Acquire));
        {
            let sent = server.state.app_catalogs.lock();
            let last = sent.last().expect("handshake must sync SetAppCatalogPaths");
            let expected1 = crate::exclusion::normalize_dir_key(r"D:\Apps\AlphaTool.exe");
            assert!(
                last.contains(&expected1),
                "handshake catalog missing {expected1}: {last:?}"
            );
        }

        // Online update pushes immediately over the existing connection.
        engine.set_apps(vec![e1.clone(), e2.clone()]);
        assert!(engine.shared.connected.load(Ordering::Acquire));
        {
            let sent = server.state.app_catalogs.lock();
            let last = sent.last().expect("live push expected");
            let expected1 = crate::exclusion::normalize_dir_key(r"D:\Apps\AlphaTool.exe");
            let expected2 = crate::exclusion::normalize_dir_key(r"D:\Apps\BetaTool.exe");
            assert!(
                last.contains(&expected1) && last.contains(&expected2),
                "live push catalog mismatch: {last:?}"
            );
        }

        engine.stop();
        drop(engine);
        server.kill();
    }

    #[test]
    fn m2_4_client_catalog_push_failure_disconnects_to_local_fallback() {
        let tmp = TempDir::new().unwrap();
        let root_path = tmp.path().to_path_buf();
        let volumes = PlatformVolumes.volumes().unwrap();
        let bound_roots = vec![BoundRoot::bind(root_path, &volumes)];
        let server = MockServer::start("m2_catalog_fail");
        let engine = make_engine(
            custom_config(),
            Some(server.pipe_name.clone()),
            volumes.clone(),
        );

        let e1 = m2_app_entry(r"D:\Apps\AlphaTool.exe", "AlphaTool.exe");
        let e2 = m2_app_entry(r"D:\Apps\FallbackTool.exe", "FallbackTool.exe");
        assert!(engine.try_connect_initial_bound_roots(bound_roots, &volumes));
        assert!(engine.shared.connected.load(Ordering::Acquire));

        engine.set_apps(vec![e1.clone()]);
        assert!(engine.shared.connected.load(Ordering::Acquire));

        // Simulate server-side failure on SetAppCatalogPaths push -> client must drop remote and keep local.
        server.state.reject_catalog.store(true, Ordering::Release);
        engine.set_apps(vec![e2.clone()]);
        assert!(
            !engine.shared.connected.load(Ordering::Acquire),
            "failed SetAppCatalogPaths push must trigger disconnect"
        );
        let fallback_has_e2 = engine.shared.local_fallback.with_store(|s| {
            s.apps_slice()
                .iter()
                .any(|a| a.file().is_some_and(|f| f.path == e2.path))
        });
        assert!(
            fallback_has_e2,
            "fallback store must retain launcher apps after disconnect"
        );
        assert_eq!(engine.shared.apps_store.read().apps().len(), 1);

        engine.stop();
        drop(engine);
        server.kill();
    }

    fn m3_launcher_app(name: &str, path: &str) -> crate::LauncherApp {
        crate::LauncherApp::from(nianova_ext_sdk::FileEntry {
            id: 0,
            name: name.to_owned(),
            path: path.to_owned(),
            parent_dir: r"C:\Tools".into(),
            extension: "exe".into(),
            category: FileCategory::App,
            size_bytes: 1024,
            modified_ts: 0,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        })
    }

    #[test]
    fn m3_service_mode_keeps_fallback_apps_empty_and_restores_on_disconnect() {
        let tmp = TempDir::new().unwrap();
        let volumes = PlatformVolumes.volumes().unwrap();
        let server = MockServer::start("m3apps");
        let engine = make_engine(
            custom_config(),
            Some(server.pipe_name.clone()),
            volumes.clone(),
        );
        engine.set_paused(true);

        let apps1 = vec![
            m3_launcher_app("m3alpha", r"C:\Tools\m3alpha.exe"),
            m3_launcher_app("m3beta", r"C:\Tools\m3beta.exe"),
        ];
        // Disconnected: launcher apps are mirrored into local_fallback and searchable.
        engine.set_launcher_apps(apps1.clone());
        assert_eq!(engine.shared.local_fallback.stats().app_count, 2);
        assert!(!engine.shared.connected.load(Ordering::Acquire));

        // Connect to live mock service: local_fallback launcher apps are cleared to 0.
        let bound_roots = vec![BoundRoot::bind(tmp.path().to_path_buf(), &volumes)];
        assert!(engine.try_connect_initial_bound_roots(bound_roots, &volumes));
        assert!(engine.shared.connected.load(Ordering::Acquire));
        assert_eq!(
            engine.shared.local_fallback.stats().app_count,
            0,
            "local_fallback must not hold launcher apps while connected to nianova-indexd"
        );

        // set_launcher_apps while connected updates apps_store only, never local_fallback.
        let apps2 = vec![
            m3_launcher_app("m3alpha", r"C:\Tools\m3alpha.exe"),
            m3_launcher_app("m3gamma", r"C:\Tools\m3gamma.exe"),
            m3_launcher_app("m3delta", r"C:\Tools\m3delta.exe"),
        ];
        engine.set_launcher_apps(apps2);
        assert!(engine.shared.connected.load(Ordering::Acquire));
        assert_eq!(engine.shared.apps_store.read().apps_slice().len(), 3);
        assert_eq!(
            engine.shared.local_fallback.stats().app_count,
            0,
            "set_launcher_apps must not copy into local_fallback while connected"
        );

        // Disconnect: stop mock service and wait for the real health/IO path to disconnect.
        server.kill();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while engine.shared.connected.load(Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!engine.shared.connected.load(Ordering::Acquire));
        assert_eq!(engine.shared.local_fallback.stats().app_count, 3);
        for name in ["m3alpha", "m3gamma", "m3delta"] {
            let query_gen = engine.shared.query_gen.load(Ordering::Relaxed);
            let found = engine.search(name, FileCategory::App, 20, &HashMap::new(), query_gen);
            assert!(
                found.is_some_and(|(hits, _)| hits.iter().any(|h| h.title.contains(name))),
                "expected '{name}' searchable from restored local_fallback after disconnect"
            );
        }

        engine.stop();
        drop(engine);
        server.kill();
    }
}
