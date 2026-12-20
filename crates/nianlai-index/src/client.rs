//! Hybrid IPC client state machine connecting to `nianlai-indexd` with automatic local fallback.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use nianlai_ext_sdk::{FileCategory, FileEntry, Result, SearchResultItem};
use nianlai_ipc::{
    CategoryCountsDto, IndexModeDto, IndexRequest, IndexResponse, IndexStatusDto,
    PROTOCOL_VERSION, SearchHitDto, VolumeBackendStatusDto, read_frame, write_frame,
};
use nianlai_platform::PlatformIpcStream;
use parking_lot::{Condvar, Mutex, RwLock};
use tracing::{debug, warn};

use crate::arena::{CategoryCounts, IndexMode, IndexStats, IndexStore};
use crate::engine::{FallbackIndexEngine, SnapshotCallback, StatusCallback};
use crate::exclusion::{ExclusionConfig, ExclusionMatcher, RuleDiff, normalize_dir_key};
use crate::ipc_conv::{
    category_counts_from_dto, exclusion_config_to_dto, index_mode_from_dto, rule_diff_from_dto,
};
use crate::snapshot::SnapshotLoadStatus;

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
    lifecycle_lock: Mutex<()>,
    current_config: RwLock<ExclusionConfig>,
    last_roots: RwLock<Vec<PathBuf>>,
    remote: Mutex<Option<PlatformIpcStream>>,
    remote_status: RwLock<Option<IndexStatusDto>>,
    service_version: RwLock<Option<String>>,
    apps_store: Arc<RwLock<IndexStore>>,
    local_fallback: Arc<FallbackIndexEngine>,
    status_callback: Arc<Mutex<Option<StatusCallback>>>,
    wake_flag: Mutex<bool>,
    wake_cvar: Condvar,
}

/// Unified index engine that connects to `nianlai-indexd` over IPC and transparently falls back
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
        let local_fallback = Arc::new(FallbackIndexEngine::new(config.clone())?);
        let shared = Arc::new(ClientShared {
            pipe_name: pipe_name.clone(),
            connect_retry,
            poll_interval,
            connect_timeout,
            connected: AtomicBool::new(false),
            in_lifecycle_transition: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            query_gen: AtomicU64::new(0),
            state_version: AtomicU64::new(0),
            lifecycle_lock: Mutex::new(()),
            current_config: RwLock::new(config),
            last_roots: RwLock::new(Vec::new()),
            remote: Mutex::new(None),
            remote_status: RwLock::new(None),
            service_version: RwLock::new(None),
            apps_store: Arc::new(RwLock::new(IndexStore::new())),
            local_fallback,
            status_callback: Arc::new(Mutex::new(None)),
            wake_flag: Mutex::new(false),
            wake_cvar: Condvar::new(),
        });

        // Register a single forwarding callback on local_fallback; suppresses events while
        // connected or inside lifecycle transitions so callbacks never fire under lifecycle_lock.
        let cb_shared = Arc::clone(&shared);
        shared.local_fallback.set_status_callback(Arc::new(move || {
            if !cb_shared.connected.load(Ordering::Acquire)
                && !cb_shared.in_lifecycle_transition.load(Ordering::Acquire)
            {
                notify_status(&cb_shared.status_callback);
            }
        }));

        let health_thread = if pipe_name.is_some() {
            let thread_shared = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name("nianlai-index-ipc-health".into())
                .spawn(move || health_loop(thread_shared))
            {
                Ok(handle) => Some(handle),
                Err(err) => {
                    warn!("failed to spawn index IPC health thread: {err}");
                    None
                }
            }
        } else {
            None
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

    /// Registers a callback invoked off-lock after a local fallback full scan commits fresh data.
    pub fn set_snapshot_callback(&self, cb: SnapshotCallback) {
        let cb_shared = Arc::clone(&self.shared);
        self.shared.local_fallback.set_snapshot_callback(Arc::new(move || {
            if !cb_shared.connected.load(Ordering::Acquire)
                && !cb_shared.in_lifecycle_transition.load(Ordering::Acquire)
            {
                cb();
            }
        }));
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

    /// Loads compact snapshot bytes into the local fallback index when disconnected from `nianlai-indexd`.
    pub fn load_snapshot_bytes(
        &self,
        bytes: &[u8],
        expected_roots: &[PathBuf],
    ) -> Result<SnapshotLoadStatus> {
        let status = {
            let _life = self.shared.lifecycle_lock.lock();
            let _suppress = TransitionGuard::enter(&self.shared.in_lifecycle_transition);
            if self.shared.connected.load(Ordering::Acquire) {
                return Ok(SnapshotLoadStatus::MismatchedConfig);
            }
            let status = self
                .shared
                .local_fallback
                .load_snapshot_bytes(bytes, expected_roots)?;
            if matches!(status, SnapshotLoadStatus::Loaded { .. }) {
                *self.shared.last_roots.write() = expected_roots.to_vec();
                self.shared.state_version.fetch_add(1, Ordering::AcqRel);
            }
            status
        };
        if matches!(status, SnapshotLoadStatus::Loaded { .. }) {
            notify_status(&self.shared.status_callback);
        }
        Ok(status)
    }

    /// Sets indexed root directories on `nianlai-indexd` (when connected) or starts a local scan.
    pub fn start_full_scan(&self, roots: Vec<PathBuf>) {
        *self.shared.last_roots.write() = roots.clone();
        self.shared.state_version.fetch_add(1, Ordering::AcqRel);

        if self.shared.connected.load(Ordering::Acquire) {
            let root_strings: Vec<String> = roots
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let req = IndexRequest::SetRoots {
                roots: root_strings,
            };
            let res = send_on_remote(&self.shared.remote, &req);
            match res {
                Ok(IndexResponse::Ack) => {
                    if let Ok(IndexResponse::Status(status)) =
                        send_on_remote(&self.shared.remote, &IndexRequest::GetStatus)
                    {
                        *self.shared.remote_status.write() = Some(status);
                    }
                    notify_status(&self.shared.status_callback);
                    return;
                }
                Ok(other) => {
                    warn!("unexpected SetRoots response from indexd: {other:?}");
                }
                Err(err) => {
                    debug!("SetRoots IPC failed: {err}");
                }
            }
            let did_disconnect = handle_disconnect(&self.shared);
            if !self.shared.stop_flag.load(Ordering::Acquire)
                && !self.shared.connected.load(Ordering::Acquire)
            {
                let latest_roots = self.shared.last_roots.read().clone();
                if !did_disconnect
                    || latest_roots.is_empty()
                    || self.shared.paused.load(Ordering::Acquire)
                {
                    self.shared.local_fallback.start_full_scan(latest_roots);
                }
            }
            return;
        }

        self.shared.local_fallback.start_full_scan(roots);
    }

    /// Applies updated exclusion rules via IPC when connected, or incrementally on local fallback.
    pub fn apply_exclusion_config(&self, next: ExclusionConfig) -> Result<RuleDiff> {
        let _ = ExclusionMatcher::compile(&next)?;

        let prev = {
            let mut guard = self.shared.current_config.write();
            let prev = guard.clone();
            *guard = next.clone();
            prev
        };
        self.shared.state_version.fetch_add(1, Ordering::AcqRel);

        if self.shared.connected.load(Ordering::Acquire) {
            let req = IndexRequest::SetExclusions {
                config: exclusion_config_to_dto(&next),
            };
            match send_on_remote(&self.shared.remote, &req) {
                Ok(IndexResponse::ExclusionsApplied(dto)) => {
                    let _ = self.shared.local_fallback.sync_config_only(next);
                    if let Ok(IndexResponse::Status(status)) =
                        send_on_remote(&self.shared.remote, &IndexRequest::GetStatus)
                    {
                        *self.shared.remote_status.write() = Some(status);
                    }
                    notify_status(&self.shared.status_callback);
                    return Ok(rule_diff_from_dto(dto));
                }
                Ok(other) => {
                    warn!("unexpected SetExclusions response from indexd: {other:?}");
                }
                Err(err) => {
                    debug!("SetExclusions IPC failed: {err}");
                }
            }
            let diff = prev.diff(&next);
            let did_disconnect = handle_disconnect(&self.shared);
            if !did_disconnect
                && !self.shared.connected.load(Ordering::Acquire)
                && !self.shared.stop_flag.load(Ordering::Acquire)
            {
                let latest_cfg = self.shared.current_config.read().clone();
                return self.shared.local_fallback.apply_exclusion_config(latest_cfg);
            }
            return Ok(diff);
        }

        self.shared.local_fallback.apply_exclusion_config(next)
    }

    /// Pauses or resumes indexing consumption.
    pub fn set_paused(&self, paused: bool) {
        let prev = self.shared.paused.swap(paused, Ordering::AcqRel);
        self.shared.state_version.fetch_add(1, Ordering::AcqRel);

        if self.shared.connected.load(Ordering::Acquire) {
            self.shared.local_fallback.sync_paused_only(paused);
            match send_on_remote(&self.shared.remote, &IndexRequest::SetPaused { paused }) {
                Ok(IndexResponse::Ack) => {
                    if let Some(status) = self.shared.remote_status.write().as_mut() {
                        status.is_paused = paused;
                        status.mode = if paused {
                            IndexModeDto::Paused
                        } else {
                            IndexModeDto::ServiceConnected
                        };
                    }
                    if prev != paused {
                        notify_status(&self.shared.status_callback);
                    }
                    return;
                }
                Ok(other) => {
                    warn!("unexpected SetPaused response from indexd: {other:?}");
                }
                Err(err) => {
                    debug!("SetPaused IPC failed: {err}");
                }
            }
            let did_disconnect = handle_disconnect(&self.shared);
            if !did_disconnect
                && !self.shared.connected.load(Ordering::Acquire)
                && !self.shared.stop_flag.load(Ordering::Acquire)
            {
                self.shared.local_fallback.set_paused(paused);
            }
        } else {
            self.shared.local_fallback.set_paused(paused);
        }
    }

    /// Returns whether indexing is currently paused.
    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    /// Updates per-user Start Menu launcher apps retained independently of service connection state.
    pub fn set_apps(&self, apps: Vec<FileEntry>) {
        self.shared.apps_store.write().replace_apps(apps.clone());
        self.shared.local_fallback.set_apps(apps);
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
            };
        }
        self.shared.local_fallback.stats()
    }

    /// Returns per-volume backend statuses reported by `nianlai-indexd`, or empty when disconnected.
    pub fn volume_statuses(&self) -> Vec<VolumeBackendStatusDto> {
        self.shared
            .remote_status
            .read()
            .as_ref()
            .map(|s| s.volumes.clone())
            .unwrap_or_default()
    }

    /// Returns the connected `nianlai-indexd` service version, or `None` when disconnected.
    pub fn service_version(&self) -> Option<String> {
        self.shared.service_version.read().clone()
    }

    /// Increments and returns the next query generation token.
    pub fn next_query_gen(&self) -> u64 {
        self.shared.query_gen.fetch_add(1, Ordering::Relaxed) + 1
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
        if self.shared.query_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }

        if !self.shared.connected.load(Ordering::Acquire) {
            return self.fallback_search(query, category, limit, mru_boost, my_gen);
        }

        let (app_hits, app_counts) = {
            let apps = self.shared.apps_store.read();
            self.shared.local_fallback.search_engine().search_with_scores(
                &apps,
                query,
                category,
                limit,
                mru_boost,
                &self.shared.query_gen,
                my_gen,
            )?
        };

        if self.shared.query_gen.load(Ordering::Relaxed) != my_gen {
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

        let response = send_on_remote(&self.shared.remote, &req);
        match response {
            Ok(IndexResponse::QueryResult {
                request_id,
                hits,
                counts,
            }) => {
                if request_id != my_gen || self.shared.query_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                Some(merge_search_results(hits, counts, app_hits, app_counts, limit))
            }
            Ok(other) => {
                warn!("unexpected Query response from indexd: {other:?}");
                handle_disconnect(&self.shared);
                self.fallback_search(query, category, limit, mru_boost, my_gen)
            }
            Err(err) => {
                debug!("Query IPC failed: {err}");
                handle_disconnect(&self.shared);
                self.fallback_search(query, category, limit, mru_boost, my_gen)
            }
        }
    }

    /// Stops background health polling, local fallback scanning, and closes any active IPC stream.
    pub fn stop(&self) {
        self.shared.stop_flag.store(true, Ordering::Release);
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
        handle_disconnect(&self.shared)
    }

    fn fallback_search(
        &self,
        query: &str,
        category: FileCategory,
        limit: usize,
        mru_boost: &HashMap<String, i64>,
        my_gen: u64,
    ) -> Option<(Vec<SearchResultItem>, CategoryCounts)> {
        if self.shared.query_gen.load(Ordering::Relaxed) != my_gen {
            return None;
        }
        let local_gen = self.shared.local_fallback.next_query_gen();
        let result = self
            .shared
            .local_fallback
            .search(query, category, limit, mru_boost, local_gen);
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
        if shared.connected.load(Ordering::Acquire) {
            match send_on_remote(&shared.remote, &IndexRequest::GetStatus) {
                Ok(IndexResponse::Status(status)) => {
                    let changed = {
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
                    handle_disconnect(&shared);
                }
                Err(err) => {
                    debug!("indexd health check failed: {err}");
                    handle_disconnect(&shared);
                }
            }
            wait_or_wake(&shared, shared.poll_interval);
        } else {
            if try_connect_and_sync(&shared) {
                wait_or_wake(&shared, shared.poll_interval);
            } else {
                wait_or_wake(&shared, shared.connect_retry);
            }
        }
    }
}

fn try_connect_and_sync(shared: &ClientShared) -> bool {
    if shared.stop_flag.load(Ordering::Acquire) {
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
        let cfg = shared.current_config.read().clone();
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
        let root_strings = roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if !matches!(
            send_round_trip(&mut stream, &IndexRequest::SetRoots { roots: root_strings }),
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
            shared.connected.store(true, Ordering::Release);
            true
        }
    };

    if committed {
        notify_status(&shared.status_callback);
    }
    committed
}

fn handle_disconnect(shared: &ClientShared) -> bool {
    let disconnected = {
        let _life = shared.lifecycle_lock.lock();
        let _suppress = TransitionGuard::enter(&shared.in_lifecycle_transition);
        if !shared.connected.swap(false, Ordering::AcqRel) {
            return false;
        }

        *shared.remote.lock() = None;
        *shared.remote_status.write() = None;
        *shared.service_version.write() = None;

        if !shared.stop_flag.load(Ordering::Acquire) {
            let cfg = shared.current_config.read().clone();
            let paused = shared.paused.load(Ordering::Acquire);
            let roots = shared.last_roots.read().clone();

            // Sync paused state silently while pruning stale entries so apply_exclusion_config
            // does not trigger a redundant scan or spurious status notification.
            shared.local_fallback.sync_paused_only(true);
            if let Err(err) = shared.local_fallback.apply_exclusion_config(cfg) {
                warn!("failed to apply exclusion config on disconnect: {err}");
            }
            shared.local_fallback.sync_paused_only(paused);
            if !roots.is_empty() {
                if paused {
                    shared.local_fallback.set_roots_pending(roots);
                } else {
                    shared.local_fallback.start_full_scan(roots);
                }
            }
        }
        true
    };

    if disconnected {
        wake_health(shared);
        notify_status(&shared.status_callback);
    }
    disconnected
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
            .then_with(|| a_item.title.chars().count().cmp(&b_item.title.chars().count()))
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
