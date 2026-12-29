//! Multi-engine `HostOcr` coordinator with lazy single-session management, idle TTL eviction,
//! background verified model downloads, and cancellation/deletion semantics.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use nianova_ext_sdk::{
    HostOcr, NianovaError, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO, OcrEngineInfo, OcrEngineStatus,
    OcrLanguageInfo, OcrRequest, OcrResult, OcrStatusSubscription, Result, validate_safe_segment,
};
use nianova_platform::{PlatformSystemOcr, SystemOcrBackend};
use parking_lot::{Mutex, RwLock};

use crate::downloader::{
    CancelSignal, DownloadError, build_http_client, compute_missing_download_bytes,
    compute_missing_download_bytes_with_runtime, is_model_installed, run_model_download_job_signal,
    runtime_dll_path, verify_runtime_integrity,
};
use crate::ppocr::PpOcrSession;
use crate::registry::{MODEL_SPECS, ModelSpec, RUNTIME_SPEC, RuntimeSpec};

/// Default idle lifetime for a loaded local ONNX session (120 seconds).
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(120);
/// Short TTL for cached system OCR language packs so newly installed packs appear at runtime.
pub const SYSTEM_LANGUAGES_CACHE_TTL: Duration = Duration::from_secs(5);
const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(100);

type StatusCallback = Arc<dyn Fn() + Send + Sync>;

/// Storage directories provided by the caller (derived from `AppStorage` bucket dirs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OcrStorageDirs {
    pub models_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub temp_dir: PathBuf,
}

struct SpecsState {
    models: Vec<ModelSpec>,
    runtime: RuntimeSpec,
    allow_loopback_http: bool,
}

struct ActiveDownload {
    job_id: String,
    cancel: Arc<CancelSignal>,
    downloaded_bytes: u64,
    total_bytes: u64,
}

enum SessionSlot {
    Unloaded,
    Loaded {
        engine_id: String,
        slot_gen: u64,
        session: Arc<Mutex<PpOcrSession>>,
        active_jobs: usize,
        pending_unload: bool,
        idle_gen: u64,
    },
}

struct IdleTimerState {
    deadline: Option<(Instant, u64)>,
    shutdown: bool,
}

/// Single lazily-spawned idle eviction thread driven by `Mutex` + `Condvar::wait_timeout`.
struct IdleTimerShared {
    state: StdMutex<IdleTimerState>,
    condvar: Condvar,
    thread_started: AtomicBool,
    handle: StdMutex<Option<std::thread::JoinHandle<()>>>,
    lifecycle_weak: OnceLock<Weak<SessionLifecycle>>,
}

impl IdleTimerShared {
    fn new() -> Self {
        Self {
            state: StdMutex::new(IdleTimerState {
                deadline: None,
                shutdown: false,
            }),
            condvar: Condvar::new(),
            thread_started: AtomicBool::new(false),
            handle: StdMutex::new(None),
            lifecycle_weak: OnceLock::new(),
        }
    }

    fn ensure_started(self: &Arc<Self>) {
        if self.thread_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let timer = Arc::clone(self);
        let weak_lifecycle = self.lifecycle_weak.get().cloned().unwrap_or_else(Weak::new);
        match std::thread::Builder::new()
            .name("ocr-idle-timer".into())
            .spawn(move || idle_timer_loop(timer, weak_lifecycle))
        {
            Ok(handle) => {
                let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(handle);
            }
            Err(err) => {
                self.thread_started.store(false, Ordering::SeqCst);
                tracing::warn!(error = %err, "failed to spawn OCR idle timer thread");
            }
        }
    }

    fn schedule(self: &Arc<Self>, deadline: Instant, slot_gen: u64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown {
                return;
            }
            st.deadline = Some((deadline, slot_gen));
            self.condvar.notify_one();
        }
        self.ensure_started();
    }

    fn clear(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.deadline = None;
        self.condvar.notify_one();
    }

    fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.deadline = None;
            self.condvar.notify_all();
        }
        let handle = {
            let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn idle_timer_loop(timer: Arc<IdleTimerShared>, weak_lifecycle: Weak<SessionLifecycle>) {
    loop {
        let fired = {
            let mut st = timer.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.shutdown {
                    return;
                }
                match st.deadline {
                    None => {
                        st = timer.condvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    Some((deadline, _)) => {
                        let now = Instant::now();
                        if now >= deadline {
                            break st.deadline.take();
                        }
                        let (next_guard, _) = timer
                            .condvar
                            .wait_timeout(st, deadline - now)
                            .unwrap_or_else(|e| e.into_inner());
                        st = next_guard;
                    }
                }
            }
        };
        // `state` mutex is released before touching `lifecycle.slot` (strict lock ordering).

        let Some((_, slot_gen)) = fired else {
            continue;
        };
        let Some(lifecycle) = weak_lifecycle.upgrade() else {
            return;
        };
        let removed = {
            let mut slot = lifecycle.slot.lock();
            let should_unload = matches!(
                &*slot,
                SessionSlot::Loaded {
                    slot_gen: cur_gen,
                    active_jobs,
                    pending_unload,
                    ..
                } if *cur_gen == slot_gen && *active_jobs == 0 && !*pending_unload
            );
            if should_unload {
                let replaced = std::mem::replace(&mut *slot, SessionSlot::Unloaded);
                match replaced {
                    SessionSlot::Loaded { session: s, .. } => Some(s),
                    SessionSlot::Unloaded => None,
                }
            } else {
                None
            }
        };
        drop(removed);
    }
}

struct SessionLifecycle {
    slot: Mutex<SessionSlot>,
    load_lock: Mutex<()>,
    next_slot_gen: AtomicU64,
    idle_ttl_ms: AtomicU64,
    idle_timer: Arc<IdleTimerShared>,
}

impl SessionLifecycle {
    fn idle_ttl(&self) -> Duration {
        Duration::from_millis(self.idle_ttl_ms.load(Ordering::Relaxed))
    }
}

/// RAII guard tracking one active inference job on a loaded session slot.
struct InferenceGuard {
    lifecycle: Weak<SessionLifecycle>,
    engine_id: String,
    slot_gen: u64,
    session: Arc<Mutex<PpOcrSession>>,
}

impl Drop for InferenceGuard {
    fn drop(&mut self) {
        let Some(lifecycle) = self.lifecycle.upgrade() else {
            return;
        };
        let ttl = lifecycle.idle_ttl();
        let mut removed_session: Option<Arc<Mutex<PpOcrSession>>> = None;
        let mut schedule_deadline = false;

        {
            let mut slot = lifecycle.slot.lock();
            if let SessionSlot::Loaded {
                engine_id,
                slot_gen,
                session: _,
                active_jobs,
                pending_unload,
                idle_gen,
            } = &mut *slot
                && *slot_gen == self.slot_gen
                && engine_id == &self.engine_id
            {
                *active_jobs = active_jobs.saturating_sub(1);
                if *pending_unload {
                    let replaced = std::mem::replace(&mut *slot, SessionSlot::Unloaded);
                    if let SessionSlot::Loaded { session: s, .. } = replaced {
                        removed_session = Some(s);
                    }
                } else {
                    *idle_gen = idle_gen.wrapping_add(1);
                    schedule_deadline = true;
                }
            }
        }

        drop(removed_session);

        if schedule_deadline {
            let deadline = Instant::now() + ttl;
            lifecycle.idle_timer.schedule(deadline, self.slot_gen);
        }
    }
}

/// Multi-engine OCR coordinator implementing [`HostOcr`].
pub struct OcrManager {
    system: Arc<dyn SystemOcrBackend>,
    dirs: OcrStorageDirs,
    subscribers: Arc<Mutex<BTreeMap<u64, StatusCallback>>>,
    next_subscriber_id: AtomicU64,
    next_job_id: AtomicU64,
    specs: RwLock<SpecsState>,
    downloads: Arc<Mutex<BTreeMap<String, ActiveDownload>>>,
    lifecycle: Arc<SessionLifecycle>,
    system_languages: Mutex<Option<(Instant, Vec<OcrLanguageInfo>)>>,
    system_languages_ttl: RwLock<Duration>,
}

fn notify_subscribers_of(subscribers: &Mutex<BTreeMap<u64, StatusCallback>>) {
    let callbacks: Vec<StatusCallback> = subscribers.lock().values().cloned().collect();
    for callback in callbacks {
        callback();
    }
}

fn dir_files_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

struct CachedInstalledBytes {
    manifest_len: u64,
    manifest_modified: SystemTime,
    total_bytes: u64,
}

static INSTALLED_BYTES_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedInstalledBytes>>> =
    OnceLock::new();

/// Checks `manifest.json` + required files with one stat each and returns the cached (or freshly
/// computed) installed directory size on complete installations, `None` otherwise. No TTL window.
fn inspect_installed_model(model_dir: &Path, spec: &ModelSpec) -> Option<u64> {
    let manifest_meta = fs::metadata(model_dir.join("manifest.json")).ok()?;
    if !manifest_meta.is_file() {
        return None;
    }
    let required_paths = spec.required_paths();
    if !required_paths
        .iter()
        .all(|rel| model_dir.join(rel).is_file())
    {
        return None;
    }

    let fingerprint = manifest_meta
        .modified()
        .ok()
        .map(|modified| (manifest_meta.len(), modified));
    let cache = INSTALLED_BYTES_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((manifest_len, manifest_modified)) = fingerprint {
        let cached = {
            let guard = cache.lock();
            guard.get(model_dir).and_then(|entry| {
                if entry.manifest_len == manifest_len
                    && entry.manifest_modified == manifest_modified
                {
                    Some(entry.total_bytes)
                } else {
                    None
                }
            })
        };
        if let Some(total_bytes) = cached {
            return Some(total_bytes);
        }
    }

    let total_bytes = dir_files_size_bytes(model_dir);
    if let Some((manifest_len, manifest_modified)) = fingerprint {
        let mut guard = cache.lock();
        if guard.len() >= 128 && !guard.contains_key(model_dir) {
            guard.clear();
        }
        guard.insert(
            model_dir.to_path_buf(),
            CachedInstalledBytes {
                manifest_len,
                manifest_modified,
                total_bytes,
            },
        );
    }
    Some(total_bytes)
}

fn model_languages() -> Vec<OcrLanguageInfo> {
    vec![OcrLanguageInfo {
        tag: OCR_LANGUAGE_AUTO.to_owned(),
        display_name: "自动（中文 / 英文）".into(),
    }]
}

impl OcrManager {
    /// Creates a coordinator with an injected system OCR backend.
    pub fn new(system: Arc<dyn SystemOcrBackend>, dirs: OcrStorageDirs) -> Self {
        Self::with_idle_ttl(system, dirs, DEFAULT_IDLE_TTL)
    }

    /// Creates a coordinator using the platform's native OCR backend.
    pub fn with_platform_system(dirs: OcrStorageDirs) -> Self {
        Self::new(Arc::new(PlatformSystemOcr), dirs)
    }

    /// Creates a coordinator with a custom session idle TTL (default is [`DEFAULT_IDLE_TTL`], 120s).
    pub fn with_idle_ttl(
        system: Arc<dyn SystemOcrBackend>,
        dirs: OcrStorageDirs,
        idle_ttl: Duration,
    ) -> Self {
        let lifecycle = Arc::new(SessionLifecycle {
            slot: Mutex::new(SessionSlot::Unloaded),
            load_lock: Mutex::new(()),
            next_slot_gen: AtomicU64::new(1),
            idle_ttl_ms: AtomicU64::new(idle_ttl.as_millis().min(u64::MAX as u128) as u64),
            idle_timer: Arc::new(IdleTimerShared::new()),
        });
        let _ = lifecycle
            .idle_timer
            .lifecycle_weak
            .set(Arc::downgrade(&lifecycle));
        Self {
            system,
            dirs,
            subscribers: Arc::new(Mutex::new(BTreeMap::new())),
            next_subscriber_id: AtomicU64::new(1),
            next_job_id: AtomicU64::new(1),
            specs: RwLock::new(SpecsState {
                models: MODEL_SPECS.to_vec(),
                runtime: RUNTIME_SPEC,
                allow_loopback_http: false,
            }),
            downloads: Arc::new(Mutex::new(BTreeMap::new())),
            lifecycle,
            system_languages: Mutex::new(None),
            system_languages_ttl: RwLock::new(SYSTEM_LANGUAGES_CACHE_TTL),
        }
    }

    /// Updates the idle TTL for subsequently scheduled idle unloads.
    pub fn set_idle_ttl(&self, idle_ttl: Duration) {
        self.lifecycle.idle_ttl_ms.store(
            idle_ttl.as_millis().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    /// Builder-style override of the idle TTL.
    pub fn with_idle_timeout(self, idle_ttl: Duration) -> Self {
        self.lifecycle.idle_ttl_ms.store(
            idle_ttl.as_millis().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        self
    }

    /// Returns the storage directories configured for this manager.
    pub fn dirs(&self) -> &OcrStorageDirs {
        &self.dirs
    }

    /// Replaces the downloadable local model specs (useful for tests or custom model sources).
    pub fn set_model_specs(&self, models: Vec<ModelSpec>) {
        self.specs.write().models = models;
    }

    /// Builder-style override of downloadable model specs.
    pub fn with_model_specs(self, models: Vec<ModelSpec>) -> Self {
        self.set_model_specs(models);
        self
    }

    /// Replaces the shared ONNX Runtime spec.
    pub fn set_runtime_spec(&self, runtime: RuntimeSpec) {
        self.specs.write().runtime = runtime;
    }

    /// Sets whether loopback `http://127.0.0.1` / `localhost` URLs are allowed for downloads.
    /// Defaults to `false` (strict HTTPS + official domain allowlist).
    pub fn set_allow_loopback_http(&self, allow: bool) {
        self.specs.write().allow_loopback_http = allow;
    }

    pub fn allow_loopback_http(&self) -> bool {
        self.specs.read().allow_loopback_http
    }

    /// Builder-style loopback HTTP opt-in (off by default).
    pub fn with_allow_loopback_http(self, allow: bool) -> Self {
        self.set_allow_loopback_http(allow);
        self
    }

    /// Convenience configuration entry for tests injecting custom specs and loopback HTTP.
    pub fn configure_downloader(
        &self,
        models: Vec<ModelSpec>,
        runtime: RuntimeSpec,
        allow_loopback_http: bool,
    ) {
        let mut specs = self.specs.write();
        specs.models = models;
        specs.runtime = runtime;
        specs.allow_loopback_http = allow_loopback_http;
    }

    /// Returns configured local model specs (custom specs if overridden, otherwise built-ins).
    pub fn configured_model_specs(&self) -> Vec<ModelSpec> {
        self.specs.read().models.clone()
    }

    /// Configured spec lookup by engine id.
    pub fn find_model_spec(&self, id: &str) -> Option<ModelSpec> {
        self.specs
            .read()
            .models
            .iter()
            .find(|s| s.id == id)
            .copied()
    }

    /// Returns whether a local ONNX session is currently held in memory.
    pub fn is_session_loaded(&self) -> bool {
        matches!(*self.lifecycle.slot.lock(), SessionSlot::Loaded { .. })
    }

    /// Returns the `engine_id` of the currently loaded session, if any.
    pub fn loaded_session_engine_id(&self) -> Option<String> {
        match &*self.lifecycle.slot.lock() {
            SessionSlot::Loaded { engine_id, .. } => Some(engine_id.clone()),
            SessionSlot::Unloaded => None,
        }
    }

    /// Immediately unloads the manager's reference to any loaded local ONNX session.
    /// In-flight inferences hold their own reference and release their session when finished.
    pub fn unload_session(&self) {
        let _load_guard = self.lifecycle.load_lock.lock();
        self.force_unload_slot_locked();
    }

    fn force_unload_slot_locked(&self) {
        let removed = {
            let mut slot = self.lifecycle.slot.lock();
            let replaced = std::mem::replace(&mut *slot, SessionSlot::Unloaded);
            match replaced {
                SessionSlot::Loaded {
                    session, engine_id, ..
                } => {
                    tracing::debug!(engine_id = %engine_id, "unloaded local OCR ONNX session");
                    Some(session)
                }
                SessionSlot::Unloaded => None,
            }
        };
        drop(removed);
        self.lifecycle.idle_timer.clear();
    }

    fn unload_matching_session(&self, engine_id: &str) {
        let removed = {
            let mut slot = self.lifecycle.slot.lock();
            let matches_engine =
                matches!(&*slot, SessionSlot::Loaded { engine_id: cur, .. } if cur == engine_id);
            if matches_engine {
                let replaced = std::mem::replace(&mut *slot, SessionSlot::Unloaded);
                match replaced {
                    SessionSlot::Loaded { session, .. } => Some(session),
                    SessionSlot::Unloaded => None,
                }
            } else {
                None
            }
        };
        let unloaded = removed.is_some();
        drop(removed);
        if unloaded {
            self.lifecycle.idle_timer.clear();
        }
    }

    fn notify_subscribers(&self) {
        notify_subscribers_of(&self.subscribers);
    }

    fn find_spec(&self, engine_id: &str) -> Option<ModelSpec> {
        self.specs
            .read()
            .models
            .iter()
            .find(|spec| spec.id == engine_id)
            .copied()
    }

    fn require_local_model(&self, engine_id: &str) -> Result<ModelSpec> {
        let spec = self.find_spec(engine_id).ok_or_else(|| {
            NianovaError::InvalidInput(format!("不支持本地模型操作的 OCR 引擎：{engine_id}"))
        })?;
        if spec.id != engine_id {
            return Err(NianovaError::InvalidInput(format!(
                "非法的 OCR 模型标识：{engine_id}"
            )));
        }
        validate_safe_segment(spec.id)
            .map_err(|err| NianovaError::InvalidInput(err.to_string()))?;
        Ok(spec)
    }

    fn system_engine_info(&self) -> OcrEngineInfo {
        let languages = self.system_languages();
        let status = if languages.is_empty() {
            OcrEngineStatus::Unavailable {
                reason: "未检测到可用的系统 OCR 语言包，请在 Windows 设置中安装 OCR 语言包".into(),
            }
        } else {
            OcrEngineStatus::Ready
        };
        OcrEngineInfo {
            id: OCR_ENGINE_SYSTEM.to_owned(),
            display_name: "Windows 系统原生 OCR".into(),
            description: "使用系统内置的文字识别引擎，无需下载模型即可使用".into(),
            requires_model: false,
            installed_bytes: None,
            status,
            languages,
        }
    }

    /// Overrides the system OCR language cache TTL (`0` disables caching; default is 5s).
    pub fn set_system_languages_cache_ttl(&self, ttl: Duration) {
        *self.system_languages_ttl.write() = ttl;
    }

    /// Builder-style override of the system OCR language cache TTL.
    pub fn with_system_languages_cache_ttl(self, ttl: Duration) -> Self {
        self.set_system_languages_cache_ttl(ttl);
        self
    }

    /// Clears the cached system OCR language list so the next query re-reads the backend.
    pub fn invalidate_system_languages_cache(&self) {
        *self.system_languages.lock() = None;
    }

    fn system_languages(&self) -> Vec<OcrLanguageInfo> {
        let ttl = *self.system_languages_ttl.read();
        let now = Instant::now();
        if ttl > Duration::ZERO
            && let Some((fetched_at, languages)) = self.system_languages.lock().as_ref()
            && now.saturating_duration_since(*fetched_at) < ttl
        {
            return languages.clone();
        }
        let languages = self.system.available_languages();
        *self.system_languages.lock() = Some((Instant::now(), languages.clone()));
        languages
    }

    fn local_model_info(
        &self,
        spec: &ModelSpec,
        runtime: &RuntimeSpec,
        active_download: Option<(u64, u64)>,
        runtime_ready: bool,
    ) -> OcrEngineInfo {
        let model_dir = self.dirs.models_dir.join(spec.id);
        let model_dir_exists = fs::metadata(&model_dir)
            .map(|meta| meta.is_dir())
            .unwrap_or(false);
        let installed_bytes = if model_dir_exists {
            inspect_installed_model(&model_dir, spec)
        } else {
            None
        };
        let model_installed = installed_bytes.is_some();
        let status = if let Some((downloaded_bytes, total_bytes)) = active_download {
            OcrEngineStatus::Downloading {
                downloaded_bytes,
                total_bytes,
            }
        } else if model_installed && runtime_ready {
            OcrEngineStatus::Ready
        } else {
            let required_bytes = if !model_dir_exists {
                spec.estimated_bytes.saturating_add(if runtime_ready {
                    0
                } else {
                    runtime.estimated_bytes
                })
            } else {
                compute_missing_download_bytes_with_runtime(
                    &self.dirs,
                    spec,
                    runtime,
                    runtime_ready,
                )
            };
            OcrEngineStatus::MissingModel { required_bytes }
        };
        OcrEngineInfo {
            id: spec.id.to_owned(),
            display_name: spec.display_name.to_owned(),
            description: spec.description.to_owned(),
            requires_model: true,
            installed_bytes,
            status,
            languages: model_languages(),
        }
    }

    fn acquire_session(&self, spec: ModelSpec) -> Result<InferenceGuard> {
        let load_guard = self.lifecycle.load_lock.lock();
        let next_slot_gen = self.lifecycle.next_slot_gen.fetch_add(1, Ordering::Relaxed);

        // Fast path: session already loaded for this engine and not marked for unload.
        {
            let mut slot = self.lifecycle.slot.lock();
            if let SessionSlot::Loaded {
                engine_id,
                slot_gen,
                session,
                active_jobs,
                pending_unload,
                ..
            } = &mut *slot
                && *engine_id == spec.id
                && !*pending_unload
            {
                *active_jobs += 1;
                let guard = InferenceGuard {
                    lifecycle: Arc::downgrade(&self.lifecycle),
                    engine_id: spec.id.to_owned(),
                    slot_gen: *slot_gen,
                    session: Arc::clone(session),
                };
                drop(slot);
                drop(load_guard);
                self.lifecycle.idle_timer.clear();
                return Ok(guard);
            }
        }

        // Switching model or cold start: release previous session reference first.
        self.force_unload_slot_locked();

        let model_dir = self.dirs.models_dir.join(spec.id);
        if !is_model_installed(&model_dir, &spec) {
            return Err(NianovaError::InvalidInput(
                "所选 OCR 模型尚未下载，请先下载模型".into(),
            ));
        }

        let runtime_spec = self.specs.read().runtime;
        let dll_path = runtime_dll_path(&self.dirs.runtime_dir, &runtime_spec);
        if !dll_path.is_file() {
            return Err(NianovaError::Platform(
                "共享 ONNX Runtime 尚未就绪，请重新下载模型以安装运行时".into(),
            ));
        }

        let loaded = PpOcrSession::load(&model_dir, &dll_path)?;
        let session_arc = Arc::new(Mutex::new(loaded));
        {
            let mut slot = self.lifecycle.slot.lock();
            *slot = SessionSlot::Loaded {
                engine_id: spec.id.to_owned(),
                slot_gen: next_slot_gen,
                session: Arc::clone(&session_arc),
                active_jobs: 1,
                pending_unload: false,
                idle_gen: 0,
            };
        }
        drop(load_guard);

        tracing::info!(engine_id = %spec.id, "loaded local OCR ONNX session");
        Ok(InferenceGuard {
            lifecycle: Arc::downgrade(&self.lifecycle),
            engine_id: spec.id.to_owned(),
            slot_gen: next_slot_gen,
            session: session_arc,
        })
    }
}

impl HostOcr for OcrManager {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        let specs = self.specs.read();
        let active: BTreeMap<String, (u64, u64)> = self
            .downloads
            .lock()
            .iter()
            .map(|(id, dl)| (id.clone(), (dl.downloaded_bytes, dl.total_bytes)))
            .collect();
        let runtime_ready = verify_runtime_integrity(&self.dirs.runtime_dir, &specs.runtime);

        let mut engines = Vec::with_capacity(specs.models.len() + 1);
        engines.push(self.system_engine_info());
        for spec in &specs.models {
            engines.push(self.local_model_info(
                spec,
                &specs.runtime,
                active.get(spec.id).copied(),
                runtime_ready,
            ));
        }
        engines
    }

    fn recognize(&self, request: OcrRequest) -> Result<OcrResult> {
        match request.engine_id.as_deref() {
            None | Some(OCR_ENGINE_SYSTEM) => {
                // Switching back to system unloads any resident local ONNX session.
                self.unload_session();
                self.system
                    .recognize(&request.image, request.language.as_deref())
            }
            Some(engine_id) => {
                let spec = self.find_spec(engine_id).ok_or_else(|| {
                    NianovaError::InvalidInput(format!("未知的 OCR 引擎：{engine_id}"))
                })?;
                validate_safe_segment(engine_id)
                    .map_err(|err| NianovaError::InvalidInput(err.to_string()))?;
                if !is_model_installed(&self.dirs.models_dir.join(spec.id), &spec) {
                    return Err(NianovaError::InvalidInput(
                        "所选 OCR 模型尚未下载，请先下载模型".into(),
                    ));
                }
                let runtime_spec = self.specs.read().runtime;
                if !verify_runtime_integrity(&self.dirs.runtime_dir, &runtime_spec) {
                    return Err(NianovaError::Platform(
                        "共享 ONNX Runtime 尚未就绪，请重新下载模型以安装运行时".into(),
                    ));
                }

                let guard = self.acquire_session(spec)?;
                let mut session = guard.session.lock();
                let mut result = session.recognize(&request.image, spec.id)?;
                result.engine_id = spec.id.to_owned();
                result.language = request
                    .language
                    .as_deref()
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty() && !tag.eq_ignore_ascii_case(OCR_LANGUAGE_AUTO))
                    .map(str::to_owned);
                drop(session);
                drop(guard);
                Ok(result)
            }
        }
    }

    fn start_model_download(&self, engine_id: &str) -> Result<()> {
        let spec = self.require_local_model(engine_id)?;
        let (runtime_spec, allow_loopback_http) = {
            let s = self.specs.read();
            (s.runtime, s.allow_loopback_http)
        };

        let model_installed = is_model_installed(&self.dirs.models_dir.join(spec.id), &spec);
        let runtime_ready = verify_runtime_integrity(&self.dirs.runtime_dir, &runtime_spec);
        if model_installed && runtime_ready {
            return Ok(());
        }

        let initial_total_bytes = compute_missing_download_bytes(&self.dirs, &spec, &runtime_spec);
        let cancel = Arc::new(CancelSignal::new());
        let job_id = {
            let seq = self.next_job_id.fetch_add(1, Ordering::Relaxed);
            format!("ocr-{engine_id}-{}-{seq}", std::process::id())
        };

        {
            let mut downloads = self.downloads.lock();
            if downloads.contains_key(engine_id) {
                // Already downloading: idempotent success.
                return Ok(());
            }
            downloads.insert(
                engine_id.to_owned(),
                ActiveDownload {
                    job_id: job_id.clone(),
                    cancel: Arc::clone(&cancel),
                    downloaded_bytes: 0,
                    total_bytes: initial_total_bytes,
                },
            );
        }

        self.notify_subscribers();

        let downloads = Arc::clone(&self.downloads);
        let subscribers = Arc::clone(&self.subscribers);
        let dirs = self.dirs.clone();
        let thread_job_id = job_id.clone();
        let thread_engine_id = engine_id.to_owned();

        let spawn_res = std::thread::Builder::new()
            .name(format!("ocr-download-{engine_id}"))
            .spawn(move || {
                let last_notify = std::sync::Mutex::new(Instant::now() - PROGRESS_NOTIFY_INTERVAL);
                let progress_downloads = Arc::clone(&downloads);
                let progress_subscribers = Arc::clone(&subscribers);
                let progress_job_id = thread_job_id.clone();
                let progress_engine_id = thread_engine_id.clone();

                let on_progress = move |downloaded: u64, total: u64| {
                    let mut total_changed = false;
                    let mut entry_found = false;
                    {
                        let mut map = progress_downloads.lock();
                        if let Some(entry) = map.get_mut(&progress_engine_id)
                            && entry.job_id == progress_job_id
                        {
                            entry_found = true;
                            total_changed = entry.total_bytes != total;
                            entry.downloaded_bytes = downloaded;
                            entry.total_bytes = total;
                        }
                    }
                    let mut last = match last_notify.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if entry_found
                        && (downloaded == 0
                            || downloaded >= total
                            || total_changed
                            || last.elapsed() >= PROGRESS_NOTIFY_INTERVAL)
                    {
                        *last = Instant::now();
                        notify_subscribers_of(&progress_subscribers);
                    }
                };

                let work = run_model_download_job_async(
                    &dirs,
                    &spec,
                    &runtime_spec,
                    &thread_job_id,
                    allow_loopback_http,
                    &cancel,
                    &on_progress,
                );

                match work {
                    Ok(()) => {
                        {
                            let mut map = downloads.lock();
                            let remove = map
                                .get(&thread_engine_id)
                                .map(|entry| entry.job_id == thread_job_id)
                                .unwrap_or(false);
                            if remove {
                                map.remove(&thread_engine_id);
                            }
                        }
                        tracing::info!(engine_id = %thread_engine_id, "OCR model download completed");
                        notify_subscribers_of(&subscribers);
                    }
                    Err(err) => {
                        {
                            let mut map = downloads.lock();
                            let remove = map
                                .get(&thread_engine_id)
                                .map(|entry| entry.job_id == thread_job_id)
                                .unwrap_or(false);
                            if remove {
                                map.remove(&thread_engine_id);
                            }
                        }
                        let _ = fs::remove_dir_all(dirs.temp_dir.join(&thread_job_id));
                        if matches!(err, DownloadError::Cancelled) || cancel.is_cancelled() {
                            tracing::info!(engine_id = %thread_engine_id, "OCR model download cancelled");
                        } else {
                            tracing::warn!(engine_id = %thread_engine_id, error = %err, "OCR model download failed");
                        }
                        notify_subscribers_of(&subscribers);
                    }
                }
            });

        if let Err(err) = spawn_res {
            self.downloads.lock().remove(engine_id);
            self.notify_subscribers();
            return Err(NianovaError::Platform(format!(
                "无法启动模型下载线程：{err}"
            )));
        }

        Ok(())
    }

    fn cancel_model_download(&self, engine_id: &str) -> Result<()> {
        let _spec = self.require_local_model(engine_id)?;
        {
            let downloads = self.downloads.lock();
            if let Some(entry) = downloads.get(engine_id) {
                entry.cancel.cancel();
            }
        }
        self.notify_subscribers();
        Ok(())
    }

    fn delete_model(&self, engine_id: &str) -> Result<()> {
        let spec = self.require_local_model(engine_id)?;
        {
            let downloads = self.downloads.lock();
            if let Some(entry) = downloads.get(engine_id) {
                entry.cancel.cancel();
            }
        }

        // Release in-memory session handles before removing files so Windows file locks clear.
        self.unload_matching_session(spec.id);

        let dir = self.dirs.models_dir.join(spec.id);
        remove_path_resilient(&dir)?;
        tracing::info!(engine_id = %spec.id, "deleted local OCR model directory");
        self.notify_subscribers();
        Ok(())
    }

    fn subscribe_status(&self, on_change: StatusCallback) -> Result<OcrStatusSubscription> {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        self.subscribers.lock().insert(id, on_change);
        let weak = Arc::downgrade(&self.subscribers);
        Ok(OcrStatusSubscription::new(move || {
            if let Some(subscribers) = weak.upgrade() {
                subscribers.lock().remove(&id);
            }
        }))
    }
}

fn remove_path_resilient(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let do_remove = |p: &Path| -> std::io::Result<()> {
        if meta.file_type().is_symlink() || meta.is_file() {
            fs::remove_file(p)
        } else if meta.is_dir() {
            fs::remove_dir_all(p)
        } else {
            Ok(())
        }
    };
    let mut last_err = None;
    for attempt in 0..5 {
        match do_remove(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap().into())
}

fn run_model_download_job_async(
    dirs: &OcrStorageDirs,
    spec: &ModelSpec,
    runtime: &RuntimeSpec,
    job_id: &str,
    allow_loopback_http: bool,
    cancel: &CancelSignal,
    on_progress: &(dyn Fn(u64, u64) + Sync),
) -> std::result::Result<(), DownloadError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DownloadError::Network(format!("初始化下载异步运行时失败：{e}")))?;
    let client = build_http_client(allow_loopback_http)?;
    rt.block_on(run_model_download_job_signal(
        &client,
        dirs,
        spec,
        runtime,
        job_id,
        allow_loopback_http,
        cancel,
        on_progress,
    ))
}

impl Drop for OcrManager {
    fn drop(&mut self) {
        {
            let downloads = self.downloads.lock();
            for entry in downloads.values() {
                entry.cancel.cancel();
            }
        }
        self.force_unload_slot_locked();
        self.lifecycle.idle_timer.shutdown();
    }
}
