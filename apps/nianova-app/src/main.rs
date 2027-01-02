//! Nianova desktop entry point (Phase 1 console subsystem for visible diagnostics).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod registry;

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use gpui_kit::QuitMode;
use nianova_core::{
    AppSettings, CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME,
    CMD_FILE_REVEAL, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN, CoreCommandCallback,
    CoreEvent, EventBus, ExtensionManager,
};
use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    BlobRef, ClipboardPayload, ClipboardReadResult, ClipboardSubscription, FileCategory, FileEntry,
    HostClipboard, HostClipboardMonitor, HostNotifier, HostOcr, HostRegionCaptureSession,
    HostScreenCapture, HostShellLauncher, HostThumbnailProvider, InstalledBrowserInfo,
    NianovaError, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO, OcrEngineInfo, OcrEngineStatus,
    OcrLanguageInfo, OcrRequest, OcrResult, OcrStatusSubscription, ScreenFrame, ScreenPoint,
    ScreenRect, ScreenSnapshot, ScrollTargetStatus, StorageBucket, WindowRegion, WindowRegionStage,
};
use nianova_index::{DEFAULT_PIPE_NAME, HybridIndexEngine, SnapshotLoadStatus};
use nianova_ocr::{OcrManager, OcrStorageDirs};
use nianova_platform::{
    AppDirsBackend, AutoLaunchBackend, ClipboardBackend, ClipboardListenerGuard,
    ClipboardPayload as PlatformClipboardPayload, ClipboardReadOutcome, FileOpsBackend,
    GlobalHotkeyBackend, HotkeyEvent, PlatformAppDirs, PlatformClipboard, PlatformFileOps,
    PlatformScreenCapture, PlatformThumbnails, ScreenCaptureBackend, ShellLaunchSpec,
    SingleInstanceGuard, ThumbnailProvider, TrayBackend, TrayEvent, TrayMouseButton, current_pid,
    desktop_monitor_layout, query_installed_app_info, spawn_detached, try_acquire_single_instance,
    wait_for_pid_exit,
};
use nianova_store::{
    AppStorage, BlobStore, RunMode, SqliteAppStorage, StorageScope, resolve_app_data_paths,
};
use nianova_ui::{
    AppServices, HOTKEY_OCCUPIED_STATUS_MSG, UiController, UpdateService, UpdateUiState,
    UpdateViewSnapshot, apply_theme_with_typography, load_exclusion_config, nianova_icon_png,
    run_smoke_sequence, seed_preset_exclusions_if_needed,
};
use nianova_ui_sdk::UiContributionRegistry;
use nianova_updater::{
    DEFAULT_MANIFEST_URL, PendingUpdateApply, UpdateManager, UpdateRunMode, UpdateState,
    UpdateTargetContext, apply_portable_staged_with_mode, cleanup_portable_update_artifacts,
    cleanup_stale_downloads, validate_release_url,
};
use parking_lot::{Mutex, RwLock};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

const TRAY_TOOLTIP: &str = "Nianova";
const AUTOLAUNCH_APP_NAME: &str = "Nianova";

thread_local! {
    static NATIVE_HANDLES: RefCell<Option<TrayBackend>> = const { RefCell::new(None) };
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    data_dir: Option<PathBuf>,
    smoke_test: bool,
    version: bool,
    wait_pid: Option<u32>,
    cleanup_update_artifacts: bool,
}

enum CoreCommandMsg {
    Execute {
        cmd_id: String,
        payload: Option<String>,
    },
    NotifyStatus {
        message: String,
    },
}

struct NativeScreenCapture(PlatformScreenCapture);

impl HostScreenCapture for NativeScreenCapture {
    fn capture_desktop(&self) -> nianova_ext_sdk::Result<ScreenSnapshot> {
        self.0.capture_desktop()
    }

    fn detect_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
    ) -> nianova_ext_sdk::Result<Vec<ScreenRect>> {
        self.0.detect_window_regions(window_id, window_bounds)
    }

    fn probe_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
        point: ScreenPoint,
        stage: WindowRegionStage,
    ) -> nianova_ext_sdk::Result<Vec<WindowRegion>> {
        self.0
            .probe_window_regions(window_id, window_bounds, point, stage)
    }

    fn scroll_target_status(
        &self,
        window_id: u64,
        region: ScreenRect,
    ) -> nianova_ext_sdk::Result<ScrollTargetStatus> {
        self.0.scroll_target_status(window_id, region)
    }

    fn start_region_session(
        &self,
        monitor_id: u64,
        region: ScreenRect,
    ) -> nianova_ext_sdk::Result<Box<dyn HostRegionCaptureSession>> {
        self.0.start_region_session(monitor_id, region)
    }

    fn scroll_region(
        &self,
        window_id: u64,
        region: ScreenRect,
        wheel_delta: i32,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> nianova_ext_sdk::Result<RegionScroll> {
        self.0
            .scroll_region(window_id, region, wheel_delta, is_current)
    }

    fn scroll_wheel_at(&self, point: ScreenPoint, wheel_delta: i32) -> nianova_ext_sdk::Result<()> {
        self.0.scroll_wheel_at(point, wheel_delta)
    }
}

struct SmokeScreenCapture;

impl HostScreenCapture for SmokeScreenCapture {
    fn capture_desktop(&self) -> nianova_ext_sdk::Result<ScreenSnapshot> {
        let (monitors, cursor) = desktop_monitor_layout()?;
        let frames = monitors
            .into_iter()
            .map(|monitor| {
                let pixels = monitor.bounds.checked_capture_pixels()?;
                ScreenFrame::new(monitor, [42, 162, 142, 255].repeat(pixels))
            })
            .collect::<nianova_ext_sdk::Result<Vec<_>>>()?;
        ScreenSnapshot::new(frames, cursor)
    }
}

struct SmokeOcrBackend;

impl HostOcr for SmokeOcrBackend {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        vec![OcrEngineInfo {
            id: OCR_ENGINE_SYSTEM.to_owned(),
            display_name: "Smoke 系统 OCR".into(),
            description: "确定性 smoke-test OCR 后端，不访问系统 OCR 服务".into(),
            requires_model: false,
            installed_bytes: None,
            status: OcrEngineStatus::Ready,
            languages: vec![OcrLanguageInfo {
                tag: OCR_LANGUAGE_AUTO.to_owned(),
                display_name: "自动".into(),
            }],
        }]
    }

    fn recognize(&self, request: OcrRequest) -> nianova_ext_sdk::Result<OcrResult> {
        Ok(OcrResult {
            engine_id: request
                .engine_id
                .unwrap_or_else(|| OCR_ENGINE_SYSTEM.to_owned()),
            language: request.language,
            text: String::new(),
            lines: Vec::new(),
            elapsed_ms: 0,
        })
    }

    fn start_model_download(&self, _engine_id: &str) -> nianova_ext_sdk::Result<()> {
        Ok(())
    }

    fn cancel_model_download(&self, _engine_id: &str) -> nianova_ext_sdk::Result<()> {
        Ok(())
    }

    fn delete_model(&self, _engine_id: &str) -> nianova_ext_sdk::Result<()> {
        Ok(())
    }

    fn subscribe_status(
        &self,
        _on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> nianova_ext_sdk::Result<OcrStatusSubscription> {
        Ok(OcrStatusSubscription::noop())
    }
}

struct NativeHostClipboard(Arc<PlatformClipboard>);

fn to_platform_payload(payload: &ClipboardPayload) -> PlatformClipboardPayload {
    match payload {
        ClipboardPayload::Text(text) => PlatformClipboardPayload::Text(text.clone()),
        ClipboardPayload::ImagePng {
            png_bytes,
            width,
            height,
        } => PlatformClipboardPayload::ImagePng {
            png_bytes: png_bytes.clone(),
            width: *width,
            height: *height,
        },
        ClipboardPayload::Files(paths) => {
            PlatformClipboardPayload::Files(paths.iter().map(PathBuf::from).collect())
        }
    }
}

fn from_platform_outcome(outcome: ClipboardReadOutcome) -> ClipboardReadResult {
    match outcome {
        ClipboardReadOutcome::Empty => ClipboardReadResult::Empty,
        ClipboardReadOutcome::SensitiveSkipped => ClipboardReadResult::SensitiveSkipped,
        ClipboardReadOutcome::Unsupported => ClipboardReadResult::Unsupported,
        ClipboardReadOutcome::Content { payload, sequence } => ClipboardReadResult::Content {
            payload: match payload {
                PlatformClipboardPayload::Text(text) => ClipboardPayload::Text(text),
                PlatformClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                } => ClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                },
                PlatformClipboardPayload::Files(paths) => ClipboardPayload::Files(
                    paths
                        .into_iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                ),
            },
            sequence,
        },
    }
}

impl HostClipboard for NativeHostClipboard {
    fn write_text(&self, text: &str) -> nianova_ext_sdk::Result<()> {
        self.0
            .write(&PlatformClipboardPayload::Text(text.to_owned()))
            .map(|_| ())
    }

    fn write_payload(&self, payload: &ClipboardPayload) -> nianova_ext_sdk::Result<u32> {
        self.0.write(&to_platform_payload(payload))
    }

    fn read_current(&self) -> nianova_ext_sdk::Result<ClipboardReadResult> {
        self.0.read().map(from_platform_outcome)
    }

    fn sequence_number(&self) -> u32 {
        self.0.sequence_number()
    }

    fn capture_foreground_window(&self) -> Option<isize> {
        self.0.foreground_window()
    }

    fn paste_to_target(&self, target_hwnd: Option<isize>) -> nianova_ext_sdk::Result<bool> {
        self.0.paste_to_window(target_hwnd)
    }
}

struct NativeHostShellLauncher {
    file_ops: Arc<dyn FileOpsBackend>,
}

impl HostShellLauncher for NativeHostShellLauncher {
    fn open_shell_target(
        &self,
        target: &str,
        args: Option<&str>,
        run_as_admin: bool,
    ) -> nianova_ext_sdk::Result<()> {
        self.file_ops.open_shell_target(&ShellLaunchSpec {
            target: target.to_owned(),
            args: args.map(str::to_owned),
            run_as_admin,
        })
    }

    fn open_url(&self, url: &str, browser_exe: Option<&str>) -> nianova_ext_sdk::Result<()> {
        let exe = browser_exe
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        self.file_ops.open_url_with_browser(url, exe.as_deref())
    }

    fn list_browsers(&self) -> Vec<InstalledBrowserInfo> {
        self.file_ops
            .discover_installed_browsers()
            .into_iter()
            .map(|b| InstalledBrowserInfo {
                id: b.id,
                name: b.name,
                executable: b.executable.to_string_lossy().into_owned(),
            })
            .collect()
    }

    fn system_tool_exists(&self, rel_name: &str) -> bool {
        self.file_ops.system_tool_exists(rel_name)
    }
}

struct NativeHostClipboardMonitor(Arc<PlatformClipboard>);

impl HostClipboardMonitor for NativeHostClipboardMonitor {
    fn subscribe(
        &self,
        on_change: Arc<dyn Fn(u32) + Send + Sync>,
    ) -> nianova_ext_sdk::Result<ClipboardSubscription> {
        let guard: ClipboardListenerGuard =
            self.0.start_listener(Box::new(move |seq| on_change(seq)))?;
        let slot = Arc::new(Mutex::new(Some(guard)));
        Ok(ClipboardSubscription::new(move || {
            let _ = slot.lock().take();
        }))
    }
}

struct ChannelHostNotifier(async_channel::Sender<CoreCommandMsg>);

impl HostNotifier for ChannelHostNotifier {
    fn notify(&self, message: &str) {
        let _ = self.0.try_send(CoreCommandMsg::NotifyStatus {
            message: message.to_owned(),
        });
    }
}

const THUMBNAIL_CACHE_NAMESPACE: &str = "thumbnails";
const APP_ICON_CACHE_NAMESPACE: &str = "app-icons";
const INDEX_CACHE_NAMESPACE: &str = "index";
const INDEX_SNAPSHOT_KEY: &str = "fallback-snapshot.bin";

fn snapshot_ref() -> BlobRef {
    BlobRef {
        bucket: StorageBucket::Cache,
        namespace: INDEX_CACHE_NAMESPACE.to_owned(),
        key: INDEX_SNAPSHOT_KEY.to_owned(),
    }
}

fn save_index_snapshot_once(engine: &HybridIndexEngine, store: &dyn BlobStore) {
    if let Err(err) = engine.persist_snapshot_stream(
        |write_fn| {
            match store.put_streaming(INDEX_SNAPSHOT_KEY, write_fn)? {
                Some(_) => {
                    tracing::info!("saved fallback index snapshot");
                }
                None => {
                    tracing::warn!("fallback index snapshot skipped (exceeded size limit)");
                }
            }
            Ok(())
        },
        || store.delete(&snapshot_ref()),
    ) {
        // A failed write remains dirty. Retry only on another change or clean exit.
        tracing::warn!(error = %err, "failed to persist fallback index snapshot");
    }
}

/// One bounded notification channel per application. The callback owns only
/// the sender. Stopping the engine closes the channel and wakes the writer.
fn spawn_snapshot_writer(
    engine: &Arc<HybridIndexEngine>,
    store: Arc<dyn BlobStore>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};
    let (wake, updates) = sync_channel(1);
    let weak = Arc::downgrade(engine);
    let worker = std::thread::Builder::new()
        .name("nianova-index-snap".into())
        .spawn(move || {
            while updates.recv().is_ok() {
                // Coalesce bursts of filesystem notifications, including updates
                // arriving during the preceding write. Shutdown skips the delay.
                loop {
                    match updates.recv_timeout(std::time::Duration::from_millis(750)) {
                        Ok(()) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => break,
                    }
                }
                let Some(engine) = weak.upgrade() else {
                    return;
                };
                save_index_snapshot_once(&engine, store.as_ref());
            }
        })?;
    engine.set_snapshot_callback(Arc::new(move || {
        let _ = wake.try_send(());
    }));
    Ok(worker)
}

fn fnv1a_64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn thumbnail_cache_key(path: &Path, size_bytes: u64, modified_ts: u128, size_px: u32) -> String {
    let canonical = fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0xaf63_dc4c_8601_ec8cu64;
    for chunk in [
        canonical.as_bytes(),
        &[0],
        &size_bytes.to_le_bytes(),
        &modified_ts.to_le_bytes(),
        &size_px.to_le_bytes(),
    ] {
        h1 = fnv1a_64_update(h1, chunk);
        h2 = fnv1a_64_update(h2.rotate_left(13) ^ 0x9e37_79b9_7f4a_7c15, chunk);
    }
    format!("{h1:016x}-{h2:016x}.png")
}

fn shell_app_icon_cache_key(aumid: &str, size_px: u32) -> String {
    let normalized = aumid.trim().to_ascii_lowercase();
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0xaf63_dc4c_8601_ec8cu64;
    for chunk in [normalized.as_bytes(), &[0], &size_px.to_le_bytes()] {
        h1 = fnv1a_64_update(h1, chunk);
        h2 = fnv1a_64_update(h2.rotate_left(13) ^ 0x9e37_79b9_7f4a_7c15, chunk);
    }
    format!("shell-app-{h1:016x}-{h2:016x}.png")
}

struct CachingHostThumbnailProvider {
    inner: PlatformThumbnails,
    cache: Option<Arc<dyn BlobStore>>,
    app_icon_cache: Option<Arc<dyn BlobStore>>,
}

impl CachingHostThumbnailProvider {
    fn metadata_cache_key(path: &Path, size_px: u32) -> Option<String> {
        fs::metadata(path)
            .or_else(|_| fs::symlink_metadata(path))
            .ok()
            .and_then(|meta| {
                meta.is_file().then(|| {
                    let modified_ts = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    thumbnail_cache_key(path, meta.len(), modified_ts, size_px)
                })
            })
    }

    fn cached_png(
        cache: Option<&Arc<dyn BlobStore>>,
        namespace: &str,
        key: Option<&str>,
    ) -> Option<Vec<u8>> {
        let (cache, key) = (cache?, key?);
        let blob_ref = BlobRef {
            bucket: StorageBucket::Cache,
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        match cache.get(&blob_ref) {
            Ok(Some(cached)) if !cached.is_empty() => Some(cached),
            _ => None,
        }
    }

    fn store_cached_png(
        cache: Option<&Arc<dyn BlobStore>>,
        key: Option<&str>,
        bytes: Option<&[u8]>,
    ) {
        if let (Some(cache), Some(key), Some(bytes)) = (cache, key, bytes)
            && !bytes.is_empty()
            && let Err(err) = cache.put(key, bytes)
        {
            tracing::debug!(key, error = %err, "failed to persist cached PNG entry");
        }
    }
}

impl HostThumbnailProvider for CachingHostThumbnailProvider {
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
        let cache_key = Self::metadata_cache_key(path, size_px);
        if let Some(cached) = Self::cached_png(
            self.cache.as_ref(),
            THUMBNAIL_CACHE_NAMESPACE,
            cache_key.as_deref(),
        ) {
            return Ok(Some(cached));
        }

        let generated = self.inner.thumbnail_png(path, size_px)?;
        Self::store_cached_png(
            self.cache.as_ref(),
            cache_key.as_deref(),
            generated.as_deref(),
        );
        Ok(generated)
    }
}

impl ThumbnailProvider for CachingHostThumbnailProvider {
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
        HostThumbnailProvider::thumbnail_png(self, path, size_px)
    }

    fn file_icon_png(&self, path: &Path, size_px: u32) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
        let cache_key = Self::metadata_cache_key(path, size_px);
        if let Some(cached) = Self::cached_png(
            self.app_icon_cache.as_ref(),
            APP_ICON_CACHE_NAMESPACE,
            cache_key.as_deref(),
        ) {
            return Ok(Some(cached));
        }

        let generated = self.inner.file_icon_png(path, size_px)?;
        Self::store_cached_png(
            self.app_icon_cache.as_ref(),
            cache_key.as_deref(),
            generated.as_deref(),
        );
        Ok(generated)
    }

    fn shell_app_icon_png(
        &self,
        aumid: &str,
        size_px: u32,
    ) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
        let trimmed = aumid.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let cache_key = Some(shell_app_icon_cache_key(trimmed, size_px));
        if let Some(cached) = Self::cached_png(
            self.app_icon_cache.as_ref(),
            APP_ICON_CACHE_NAMESPACE,
            cache_key.as_deref(),
        ) {
            return Ok(Some(cached));
        }
        let generated = self.inner.shell_app_icon_png(trimmed, size_px)?;
        Self::store_cached_png(
            self.app_icon_cache.as_ref(),
            cache_key.as_deref(),
            generated.as_deref(),
        );
        Ok(generated)
    }
}

enum AppSignal {
    IndexStatusChanged,
    UpdateStateChanged,
}

struct AppUpdateService {
    manager: Arc<UpdateManager>,
    file_ops: Arc<dyn FileOpsBackend>,
}

impl UpdateService for AppUpdateService {
    fn snapshot(&self) -> UpdateViewSnapshot {
        let snap = self.manager.snapshot();
        let is_custom_mode = snap.mode == UpdateRunMode::Custom;
        let is_portable_mode = snap.mode == UpdateRunMode::Portable;
        let state = match snap.state {
            UpdateState::Idle => UpdateUiState::Idle,
            UpdateState::Checking => UpdateUiState::Checking,
            UpdateState::UpToDate => UpdateUiState::UpToDate,
            UpdateState::Available { manifest } => {
                let size_bytes = if snap.mode == UpdateRunMode::Portable {
                    manifest.assets.windows_x64_portable.size
                } else {
                    manifest.assets.windows_x64_setup.size
                };
                UpdateUiState::Available {
                    version: manifest.version,
                    pub_date: manifest.pub_date,
                    size_bytes,
                    notes_md: manifest.notes_md,
                    release_url: manifest.release_url,
                }
            }
            UpdateState::IncompatibleAvailable { manifest, reason } => {
                let size_bytes = if snap.mode == UpdateRunMode::Portable {
                    manifest.assets.windows_x64_portable.size
                } else {
                    manifest.assets.windows_x64_setup.size
                };
                UpdateUiState::IncompatibleAvailable {
                    version: manifest.version,
                    pub_date: manifest.pub_date,
                    size_bytes,
                    reason,
                    notes_md: manifest.notes_md,
                    release_url: manifest.release_url,
                }
            }
            UpdateState::Downloading {
                manifest,
                downloaded,
                total,
            } => UpdateUiState::Downloading {
                version: manifest.version,
                downloaded,
                total,
            },
            UpdateState::ReadyToInstall {
                manifest,
                artifact_path: _,
                staging_dir: _,
            } => {
                let incompatible = matches!(
                    nianova_updater::classify_update(&snap.current_version, &manifest),
                    nianova_updater::UpdateCompatibility::IncompatibleUpgrade { .. }
                );
                UpdateUiState::ReadyToInstall {
                    version: manifest.version,
                    pub_date: manifest.pub_date,
                    notes_md: manifest.notes_md,
                    release_url: manifest.release_url,
                    incompatible,
                }
            }
            UpdateState::Applying { version } => UpdateUiState::Applying { version },
            UpdateState::Error { message } => UpdateUiState::Error { message },
        };
        UpdateViewSnapshot {
            current_version: snap.current_version,
            is_custom_mode,
            is_portable_mode,
            state,
            last_checked_ts: snap.last_checked_ts,
        }
    }

    fn check_now(&self) {
        self.manager.start_check(true);
    }

    fn start_download(&self) {
        self.manager.start_download();
    }

    fn cancel_download(&self) {
        self.manager.cancel_download();
    }

    fn skip_version(&self, version: &str) {
        self.manager.set_skipped_version(Some(version.to_owned()));
    }

    fn set_auto_download(&self, enabled: bool) {
        self.manager.set_auto_download(enabled);
    }

    fn prepare_and_request_apply(&self) -> Result<bool> {
        self.manager
            .prepare_and_request_apply()
            .map_err(|err| anyhow!("{err}"))
    }

    fn open_gui_installer(&self) -> Result<()> {
        let (installer, args) = self
            .manager
            .prepare_gui_installer()
            .map_err(|err| anyhow!("{err}"))?;
        let workdir = self.manager.target_context().updates_cache_dir();
        spawn_detached(&installer, &args, Some(&workdir)).map_err(|err| anyhow!("{err}"))
    }

    fn open_release_page(&self, url: &str) -> Result<()> {
        let validated = validate_release_url(url).map_err(|err| anyhow!("{err}"))?;
        self.file_ops
            .open_path(Path::new(validated.as_str()))
            .map_err(|err| anyhow!("{err}"))
    }
}

fn spawn_update_scheduler(
    manager: Arc<UpdateManager>,
    storage: Arc<SqliteAppStorage>,
) -> (
    std::sync::mpsc::SyncSender<()>,
    Option<std::thread::JoinHandle<()>>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    let (stop_tx, stop_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let handle = std::thread::Builder::new()
        .name("nianova-update-sched".into())
        .spawn(move || {
            let mut delay = Duration::from_secs(30);
            loop {
                match stop_rx.recv_timeout(delay) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let auto_check = AppSettings::load(storage.as_ref())
                    .map(|s| s.update.auto_check)
                    .unwrap_or(true);
                if auto_check {
                    manager.start_check(false);
                }
                delay = Duration::from_secs(24 * 60 * 60);
            }
        })
        .ok();
    (stop_tx, handle)
}

#[derive(Clone)]
struct LogFileMakeWriter(Arc<Mutex<fs::File>>);

struct LogFileWriter(Arc<Mutex<fs::File>>);

impl Write for LogFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().flush()
    }
}

impl<'a> fmt::MakeWriter<'a> for LogFileMakeWriter {
    type Writer = LogFileWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogFileWriter(Arc::clone(&self.0))
    }
}

fn parse_cli_args<I, S>(args: I) -> std::result::Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "--smoke-test" => parsed.smoke_test = true,
            "--version" => parsed.version = true,
            "--cleanup-update-artifacts" => parsed.cleanup_update_artifacts = true,
            "--wait-pid" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --wait-pid <pid>".to_owned())?;
                let pid = value
                    .as_ref()
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --wait-pid value: {}", value.as_ref()))?;
                parsed.wait_pid = Some(pid);
            }
            "--data-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --data-dir <path>".to_owned())?;
                let value = value.as_ref();
                if value.trim().is_empty() {
                    return Err("value for --data-dir cannot be empty".to_owned());
                }
                parsed.data_dir = Some(PathBuf::from(value));
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err("value for --data-dir cannot be empty".to_owned());
                    }
                    parsed.data_dir = Some(PathBuf::from(value));
                } else {
                    return Err(format!(
                        "unknown argument: {arg}\nusage: nianova-app [--data-dir <path>] [--wait-pid <pid>] [--cleanup-update-artifacts] [--smoke-test] [--version]"
                    ));
                }
            }
        }
    }
    Ok(parsed)
}

fn init_logging(log_dir: &Path) -> Result<()> {
    let log_path = log_dir.join("nianova.log");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    let file_writer = LogFileMakeWriter(Arc::new(Mutex::new(file)));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stdout))
        .with(fmt::layer().with_ansi(false).with_writer(file_writer))
        .try_init()
        .map_err(|err| anyhow!("failed to initialize tracing subscriber: {err}"))?;

    tracing::info!(log_file = %log_path.display(), "logging initialized");
    Ok(())
}

fn build_file_entry_from_path(path_str: &str) -> FileEntry {
    let path = Path::new(path_str);
    let is_dir = path.is_dir();
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path_str.to_owned());
    let parent_dir = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = if is_dir {
        String::new()
    } else {
        path.extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let category = FileCategory::from_extension(&extension, is_dir);
    FileEntry {
        id: 0,
        name,
        path: path_str.to_owned(),
        parent_dir,
        extension,
        category,
        size_bytes: 0,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

fn dispatch_core_command(
    controller: &UiController,
    cmd_id: &str,
    payload: Option<&str>,
    cx: &mut gpui_kit::App,
) {
    match cmd_id {
        CMD_SEARCH_TOGGLE | CMD_SEARCH_FULL | CMD_SETTINGS_OPEN | CMD_APP_QUIT => {
            if let Err(err) = controller.execute_command(cmd_id, payload, cx) {
                tracing::warn!(cmd_id, error = %err, "core command failed");
            }
        }
        CMD_FILE_OPEN | CMD_FILE_REVEAL | CMD_FILE_COPY_PATH | CMD_FILE_DELETE => {
            let Some(path) = payload.filter(|p| !p.is_empty()) else {
                tracing::warn!(cmd_id, "core file command missing path payload");
                return;
            };
            let entry = build_file_entry_from_path(path);
            if let Err(err) = controller.execute_file_action(cmd_id, &entry, cx) {
                tracing::warn!(cmd_id, path, error = %err, "core file command failed");
            }
        }
        CMD_FILE_RENAME => {
            // Inline rename is driven directly by SearchView's in-window rename bar.
            tracing::debug!(
                cmd_id,
                payload,
                "CMD_FILE_RENAME is UI-only; ignored on core callback"
            );
        }
        other => {
            // Do not route back into ExtensionManager to avoid recursive callback loops.
            tracing::warn!(cmd_id = other, "unhandled core command callback");
        }
    }
}

fn run(cli: CliArgs) -> Result<()> {
    let exe_path = std::env::current_exe().context("failed to determine executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("executable path has no parent directory")?;
    let app_dirs = PlatformAppDirs;

    if let Some(pid) = cli.wait_pid {
        match wait_for_pid_exit(pid, std::time::Duration::from_secs(30)) {
            Ok(true) => {}
            Ok(false) => {
                return Err(anyhow!(
                    "timed out waiting for previous Nianova instance (PID {pid}) to exit"
                ));
            }
            Err(err) => {
                return Err(anyhow!(
                    "failed waiting for previous Nianova instance (PID {pid}): {err}"
                ));
            }
        }
    }

    let paths = resolve_app_data_paths(
        exe_dir,
        cli.data_dir.as_deref(),
        app_dirs.user_data_base_dir().as_deref(),
        StorageScope::User,
    )
    .map_err(|err| anyhow!("{err}"))?;
    let is_update_restart = cli.wait_pid.is_some() || cli.cleanup_update_artifacts;
    let mut single_instance_guard: Option<SingleInstanceGuard> = if is_update_restart {
        // Update relaunches can race the old process's mutex handle teardown; retry briefly.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(guard) =
                try_acquire_single_instance(&paths.root).map_err(|err| anyhow!("{err}"))?
            {
                break Some(guard);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    } else {
        try_acquire_single_instance(&paths.root).map_err(|err| anyhow!("{err}"))?
    };
    if single_instance_guard.is_none() {
        eprintln!(
            "Nianova is already running for data directory: {}",
            paths.root.display()
        );
        return Ok(());
    }
    paths.ensure_dirs().map_err(|err| anyhow!("{err}"))?;

    init_logging(&paths.bucket_dir(StorageBucket::Logs))?;
    tracing::info!(
        mode = ?paths.mode,
        root = %paths.root.display(),
        smoke_test = cli.smoke_test,
        "starting Nianova"
    );

    let storage = Arc::new(SqliteAppStorage::open(paths).map_err(|err| anyhow!("{err}"))?);
    if cli.cleanup_update_artifacts {
        cleanup_portable_update_artifacts(exe_dir);
    }
    if !cli.smoke_test {
        cleanup_stale_downloads(
            &storage.info().bucket_dir(StorageBucket::Cache),
            env!("CARGO_PKG_VERSION"),
        );
    }
    if let Err(err) = storage.clear_bucket(StorageBucket::Temp) {
        tracing::warn!(error = %err, "failed to clear stale temp bucket on startup");
    }

    let mut settings = AppSettings::load(storage.as_ref()).map_err(|err| anyhow!("{err}"))?;

    if let Err(err) = seed_preset_exclusions_if_needed(storage.as_ref()) {
        tracing::warn!(error = %err, "failed to seed preset exclusion rules");
    }
    let exclusion_config = nianova_ui::runtime::effective_exclusions(
        storage.as_ref(),
        load_exclusion_config(storage.as_ref(), &settings),
    );
    let observed_volumes = if cli.smoke_test {
        Vec::new()
    } else {
        nianova_platform::VolumeBackend::volumes(&nianova_platform::PlatformVolumes)
            .unwrap_or_default()
    };
    let original_settings = settings.clone();
    let search_locations = if cli.smoke_test {
        Default::default()
    } else {
        app_dirs.default_search_locations()
    };
    let service_bound_roots = nianova_ui::runtime::effective_bound_roots_for_mode(
        &mut settings,
        &search_locations,
        &observed_volumes,
        true,
    );
    let fallback_bound_roots = nianova_ui::runtime::effective_bound_roots_for_mode(
        &mut settings,
        &search_locations,
        &observed_volumes,
        false,
    );
    let bound_exclusions = nianova_ui::runtime::configured_bound_exclusions(
        &mut settings,
        &exclusion_config,
        &observed_volumes,
    );
    if !cli.smoke_test && settings != original_settings {
        settings
            .save(storage.as_ref())
            .map_err(|err| anyhow!("{err}"))?;
    }
    // Portable mode does not auto-install/register `nianova-indexd`, yet still attempts
    // to connect and falls back automatically per `docs/architecture.md` §5.9.1.
    let index_engine = Arc::new(
        HybridIndexEngine::new(
            exclusion_config.clone(),
            (!cli.smoke_test).then(|| DEFAULT_PIPE_NAME.to_owned()),
        )
        .map_err(|err| anyhow!("{err}"))?,
    );
    index_engine.set_paused(settings.index_paused);
    index_engine.set_bound_exclusions(bound_exclusions);

    let events = EventBus::new();
    let (hotkey_tx, hotkey_rx) = async_channel::unbounded::<HotkeyEvent>();
    let (tray_tx, tray_rx) = async_channel::unbounded::<TrayEvent>();
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<CoreCommandMsg>();
    let (signal_tx, signal_rx) = async_channel::bounded::<AppSignal>(16);

    let tx_idx = signal_tx.clone();
    index_engine.set_status_callback(Arc::new(move || {
        let _ = tx_idx.try_send(AppSignal::IndexStatusChanged);
    }));

    let index_for_device_change = Arc::clone(&index_engine);
    TrayBackend::set_device_change_handler(Box::new(move || {
        tracing::debug!("WM_DEVICECHANGE volume event received; waking index volume probe");
        index_for_device_change.notify_volumes_changed();
    }));

    let index_cache_store: Option<Arc<dyn BlobStore>> =
        match storage.blobs(StorageBucket::Cache, INDEX_CACHE_NAMESPACE) {
            Ok(store) => Some(Arc::from(store)),
            Err(err) => {
                tracing::warn!(error = %err, "index cache bucket unavailable; snapshot disabled");
                None
            }
        };
    let snapshot_writer = index_cache_store
        .as_ref()
        .filter(|_| !cli.smoke_test)
        .and_then(|store| {
            spawn_snapshot_writer(&index_engine, store.clone())
                .map_err(|err| {
                    tracing::warn!(error = %err, "failed to spawn index snapshot thread");
                })
                .ok()
        });

    let cmd_tx_cb = cmd_tx.clone();
    let core_callback: CoreCommandCallback = Arc::new(move |cmd_id, payload| {
        cmd_tx_cb
            .try_send(CoreCommandMsg::Execute {
                cmd_id: cmd_id.to_owned(),
                payload: payload.map(str::to_owned),
            })
            .map_err(|err| {
                NianovaError::Other(format!("failed to enqueue core command {cmd_id}: {err}"))
            })
    });

    let platform_clipboard = Arc::new(PlatformClipboard);
    let host_clipboard: Arc<dyn HostClipboard> =
        Arc::new(NativeHostClipboard(Arc::clone(&platform_clipboard)));
    let host_clipboard_monitor: Arc<dyn HostClipboardMonitor> =
        Arc::new(NativeHostClipboardMonitor(platform_clipboard));
    let host_notifier: Arc<dyn HostNotifier> = Arc::new(ChannelHostNotifier(cmd_tx));
    let thumbnail_cache: Option<Arc<dyn BlobStore>> = match storage
        .blobs(StorageBucket::Cache, THUMBNAIL_CACHE_NAMESPACE)
    {
        Ok(store) => Some(Arc::from(store)),
        Err(err) => {
            tracing::warn!(error = %err, "thumbnail cache bucket unavailable; caching disabled");
            None
        }
    };
    let app_icon_cache: Option<Arc<dyn BlobStore>> = match storage
        .blobs(StorageBucket::Cache, APP_ICON_CACHE_NAMESPACE)
    {
        Ok(store) => Some(Arc::from(store)),
        Err(err) => {
            tracing::warn!(error = %err, "app icon cache bucket unavailable; disk caching disabled");
            None
        }
    };
    let shared_thumbnails = Arc::new(CachingHostThumbnailProvider {
        inner: PlatformThumbnails,
        cache: thumbnail_cache,
        app_icon_cache,
    });
    let host_thumbnails: Arc<dyn HostThumbnailProvider> =
        Arc::clone(&shared_thumbnails) as Arc<dyn HostThumbnailProvider>;
    let ui_thumbnails: Arc<dyn ThumbnailProvider> =
        Arc::clone(&shared_thumbnails) as Arc<dyn ThumbnailProvider>;
    let mut manager = ExtensionManager::with_full_services(
        storage.clone(),
        events.clone(),
        host_clipboard,
        host_notifier,
        host_thumbnails,
    );
    let host_capture: Arc<dyn HostScreenCapture> = if cli.smoke_test {
        Arc::new(SmokeScreenCapture)
    } else {
        Arc::new(NativeScreenCapture(PlatformScreenCapture))
    };
    manager.set_screen_capture_backend(host_capture);
    let host_ocr: Arc<dyn HostOcr> = if cli.smoke_test {
        Arc::new(SmokeOcrBackend)
    } else {
        let data_dir = storage.info().bucket_dir(StorageBucket::Data);
        let temp_dir = storage.info().bucket_dir(StorageBucket::Temp);
        Arc::new(OcrManager::with_platform_system(OcrStorageDirs {
            models_dir: data_dir.join("ocr-models"),
            runtime_dir: data_dir.join("ocr-runtime"),
            temp_dir: temp_dir.join("ocr-downloads"),
        }))
    };
    manager.set_ocr_backend(host_ocr);
    manager.set_clipboard_monitor(host_clipboard_monitor);
    let file_ops: Arc<dyn FileOpsBackend> = Arc::new(PlatformFileOps);
    manager.set_shell_launcher(Arc::new(NativeHostShellLauncher {
        file_ops: Arc::clone(&file_ops),
    }));
    manager.set_context_menu_policy(settings.context_menu_policy.clone());
    manager.set_preview_routes(settings.preview_routes.clone());
    let mut ui_contributions = UiContributionRegistry::new();
    registry::register_builtin_extensions(&mut manager, &mut ui_contributions, core_callback)
        .map_err(|err| anyhow!("{err}"))?;
    manager.activate_with_preferences(
        &settings.enabled_extensions,
        &settings.disabled_extensions,
        &settings.hotkey_overrides,
    );
    let ext_manager = Arc::new(RwLock::new(manager));
    let ui_contributions = Arc::new(RwLock::new(ui_contributions));

    let update_run_mode = match storage.info().mode {
        RunMode::Installed => UpdateRunMode::Installed,
        RunMode::Portable => UpdateRunMode::Portable,
        RunMode::Custom => UpdateRunMode::Custom,
    };
    let installed_info = if update_run_mode == UpdateRunMode::Installed && !cli.smoke_test {
        query_installed_app_info(exe_dir)
    } else {
        None
    };
    let update_ctx = UpdateTargetContext {
        current_version: env!("CARGO_PKG_VERSION").to_owned(),
        mode: update_run_mode,
        exe_dir: exe_dir.to_path_buf(),
        cache_dir: storage.info().bucket_dir(StorageBucket::Cache),
        manifest_url: DEFAULT_MANIFEST_URL.to_owned(),
        install_scope: installed_info.as_ref().map(|i| i.scope),
        indexd_service_in_dir: installed_info
            .as_ref()
            .is_some_and(|i| i.indexd_service_in_dir),
    };
    let update_manager = Arc::new(UpdateManager::new(
        update_ctx,
        settings.update.skipped_version.clone(),
        settings.update.last_checked_ts,
        settings.update.auto_download,
    ));
    {
        let tx_upd = signal_tx.clone();
        update_manager.set_callback(Arc::new(move || {
            let _ = tx_upd.try_send(AppSignal::UpdateStateChanged);
        }));
        let storage_for_ts = Arc::clone(&storage);
        update_manager.set_on_checked_ts(Arc::new(move |ts| {
            if let Ok(mut latest) = AppSettings::load(storage_for_ts.as_ref()) {
                latest.update.last_checked_ts = Some(ts);
                let _ = latest.save(storage_for_ts.as_ref());
            }
        }));
    }
    let update_service: Arc<dyn UpdateService> = Arc::new(AppUpdateService {
        manager: Arc::clone(&update_manager),
        file_ops: Arc::clone(&file_ops),
    });
    let (update_sched_stop, update_sched_handle) = if !cli.smoke_test {
        let (tx, handle) =
            spawn_update_scheduler(Arc::clone(&update_manager), Arc::clone(&storage));
        (Some(tx), handle)
    } else {
        (None, None)
    };
    if !cli.smoke_test {
        // Probe nianova-indexd first with a short timeout so startup avoids reading and
        // deserializing the (up to 128 MiB) local fallback snapshot when the service is live.
        let connected_to_service =
            index_engine.try_connect_initial_bound_roots(service_bound_roots, &observed_volumes);

        if connected_to_service {
            tracing::info!(
                "connected to nianova-indexd during startup probe; skipping local fallback snapshot load and initial directory scan"
            );
        } else {
            let roots =
                index_engine.prepare_bound_snapshot(&fallback_bound_roots, &observed_volumes);
            match storage.cache_namespace_dir("index-mmap") {
                Ok(dir) => index_engine.set_mmap_dir_with_roots(dir, &roots),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to create index-mmap cache directory; falling back to in-memory index")
                }
            }
            if !roots.is_empty()
                && !index_engine.is_mmap_active()
                && let Some(ref cache_store) = index_cache_store
            {
                match cache_store.open_read(&snapshot_ref()) {
                    Ok(Some(reader)) => match index_engine.load_snapshot_reader(reader, &roots) {
                        Ok(SnapshotLoadStatus::Loaded {
                            file_count,
                            dir_count,
                            saved_at_ts,
                        }) => {
                            tracing::info!(
                                file_count,
                                dir_count,
                                saved_at_ts,
                                "hydrated fallback index snapshot"
                            );
                        }
                        Ok(SnapshotLoadStatus::MismatchedConfig) => {
                            tracing::info!(
                                "fallback index snapshot skipped: roots or exclusions changed"
                            );
                        }
                        Ok(SnapshotLoadStatus::InvalidOrCorrupt) => {
                            tracing::warn!("fallback index snapshot skipped: invalid or corrupt");
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to load fallback index snapshot");
                        }
                    },
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to read fallback index snapshot");
                    }
                }
            }
            tracing::info!(roots = ?roots, "configuring initial directory scan");
            index_engine.apply_bound_roots(fallback_bound_roots);
        }
    } else {
        tracing::info!("smoke-test mode: skipping full directory scan");
    }

    let initial_theme = settings.theme;
    let initial_font_family = settings.font_family.clone();
    let initial_font_size_px = settings.effective_font_size_px();
    let initial_animations_enabled = settings.animations_enabled;
    let smoke_mode = cli.smoke_test;

    GlobalHotkeyBackend::set_event_handler(hotkey_tx);
    TrayBackend::set_event_handler(tray_tx);

    let index_for_exit = Arc::clone(&index_engine);
    let updater_for_exit = Arc::clone(&update_manager);
    let storage_ui = storage;
    let ext_ui = ext_manager;
    let ui_contrib_ui = ui_contributions;
    let index_ui = index_engine;
    let file_ops_ui = file_ops;
    let events_ui = events;

    let app = gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets);
    let app = if !smoke_mode {
        // Start in the system tray without initializing D3D11 or spawning VSyncProvider.
        // Window entry points attach the GPU on demand via `ensure_windowed`.
        app.with_windowing(gpui_kit::WindowingRequest::Headless)
    } else {
        app
    };
    app.run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::component::set_locale("zh-CN");
        nianova_ui_sdk::design::init_design_style(
            nianova_ui_sdk::design::DesignPreset::Material3,
            cx,
        );
        if let Err(err) = apply_theme_with_typography(
            initial_theme,
            initial_font_family.as_deref(),
            initial_font_size_px,
            cx,
        ) {
            tracing::warn!(error = %err, ?initial_theme, "failed to apply initial theme");
        }
        cx.set_reduce_motion(!initial_animations_enabled);

        let hotkeys = match GlobalHotkeyBackend::new() {
            Ok(backend) => Some(Rc::new(backend)),
            Err(err) => {
                tracing::warn!(error = %err, "global hotkey backend unavailable");
                None
            }
        };

        match TrayBackend::from_png_bytes(TRAY_TOOLTIP, nianova_icon_png()) {
            Ok(tray) => {
                NATIVE_HANDLES.with(|slot| {
                    *slot.borrow_mut() = Some(tray);
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "system tray icon unavailable");
            }
        }

        let autolaunch = match AutoLaunchBackend::new(AUTOLAUNCH_APP_NAME, &exe_path, &[]) {
            Ok(backend) => Some(Arc::new(backend)),
            Err(err) => {
                tracing::warn!(error = %err, "auto-launch backend unavailable");
                None
            }
        };

        if let Some(backend) = &autolaunch {
            match backend.is_enabled() {
                Ok(enabled) => settings.auto_launch = enabled,
                Err(err) => tracing::warn!(%err, "failed to read auto-launch state"),
            }
        }
        let services = Rc::new(AppServices {
            storage: storage_ui,
            ext_manager: ext_ui,
            ui_contributions: ui_contrib_ui,
            index_engine: index_ui,
            settings: RwLock::new(settings),
            file_ops: file_ops_ui,
            search_locations,
            thumbnails: ui_thumbnails,
            autolaunch,
            hotkeys,
            events: events_ui,
            updater: Some(update_service),
            mru_cache: Default::default(),
        });

        let controller = UiController::new(services, smoke_mode);
        controller.install_idle_release_observer(cx);
        controller.install_core_event_observer(cx);
        controller.reschedule_idle_memory_release(cx);
        controller.refresh_launcher_apps(cx);
        let failures = controller.sync_os_hotkeys();
        if !failures.is_empty() {
            tracing::warn!(?failures, "some global hotkeys failed to register");
            controller.set_search_status(HOTKEY_OCCUPIED_STATUS_MSG.to_owned(), cx);
        }

        let ctrl_hk = controller.clone();
        cx.spawn(async move |cx| {
            while let Ok(event) = hotkey_rx.recv().await {
                if event.pressed {
                    cx.update(|cx| ctrl_hk.handle_os_hotkey(event.id, cx));
                }
            }
        })
        .detach();

        let ctrl_tray = controller.clone();
        cx.spawn(async move |cx| {
            while let Ok(TrayEvent::Click { rect, button }) = tray_rx.recv().await {
                if matches!(button, TrayMouseButton::Left | TrayMouseButton::Right) {
                    cx.update(|cx| ctrl_tray.toggle_tray_popover(rect, cx));
                }
            }
        })
        .detach();

        let ctrl_cmd = controller.clone();
        cx.spawn(async move |cx| {
            while let Ok(msg) = cmd_rx.recv().await {
                match msg {
                    CoreCommandMsg::Execute { cmd_id, payload } => {
                        cx.update(|cx| {
                            dispatch_core_command(&ctrl_cmd, &cmd_id, payload.as_deref(), cx)
                        });
                    }
                    CoreCommandMsg::NotifyStatus { message } => {
                        cx.update(|cx| {
                            ctrl_cmd.set_search_status(message, cx);
                        });
                    }
                }
            }
        })
        .detach();

        let ctrl_sig = controller.clone();
        cx.spawn(async move |cx| {
            while let Ok(sig) = signal_rx.recv().await {
                match sig {
                    AppSignal::IndexStatusChanged => {
                        cx.update(|cx| {
                            ctrl_sig
                                .services()
                                .events
                                .publish(&CoreEvent::IndexStatusChanged);
                            ctrl_sig.notify_index_status_changed(cx);
                        });
                    }
                    AppSignal::UpdateStateChanged => {
                        cx.update(|cx| {
                            ctrl_sig.notify_update_state_changed(cx);
                            ctrl_sig.reschedule_idle_memory_release(cx);
                        });
                    }
                }
            }
        })
        .detach();

        if smoke_mode {
            run_smoke_sequence(controller, cx);
        } else {
            tracing::info!("Nianova ready (idle in system tray)");
        }
    });

    if let Some(stop_tx) = update_sched_stop {
        let _ = stop_tx.try_send(());
    }
    if let Some(handle) = update_sched_handle {
        let _ = handle.join();
    }

    index_for_exit.stop();
    if let Some(writer) = snapshot_writer
        && writer.join().is_err()
    {
        tracing::warn!("index snapshot worker panicked");
    }
    if !smoke_mode
        && index_for_exit.is_snapshot_dirty()
        && let Some(ref cache_store) = index_cache_store
    {
        save_index_snapshot_once(&index_for_exit, cache_store.as_ref());
    }

    NATIVE_HANDLES.with(|slot| {
        *slot.borrow_mut() = None;
    });

    if let Some(pending) = updater_for_exit.take_pending_apply() {
        let cache_updates_dir = updater_for_exit.target_context().updates_cache_dir();
        // Release the single-instance mutex before launching installers or the updated app
        // so the next instance never sees this exiting process as a live owner.
        drop(single_instance_guard.take());
        match pending {
            PendingUpdateApply::AlreadyLaunched => {
                tracing::info!("elevated installer already launched; exiting for update handoff");
            }
            PendingUpdateApply::InstalledSilent {
                installer_path,
                args,
            } => {
                if installer_path.is_file() {
                    tracing::info!(installer = %installer_path.display(), "launching silent updater");
                    if let Err(err) =
                        spawn_detached(&installer_path, &args, Some(&cache_updates_dir))
                    {
                        tracing::error!(error = %err, "failed to launch silent updater");
                    }
                } else {
                    tracing::error!(
                        installer = %installer_path.display(),
                        "silent updater installer file does not exist; cannot launch"
                    );
                }
            }
            PendingUpdateApply::InstalledGui {
                installer_path,
                args,
            } => {
                if installer_path.is_file() {
                    tracing::info!(installer = %installer_path.display(), "launching GUI updater");
                    if let Err(err) =
                        spawn_detached(&installer_path, &args, Some(&cache_updates_dir))
                    {
                        tracing::error!(error = %err, "failed to launch GUI updater");
                    }
                } else {
                    tracing::error!(
                        installer = %installer_path.display(),
                        "GUI updater installer file does not exist; cannot launch"
                    );
                }
            }
            PendingUpdateApply::PortableStaged {
                exe_dir,
                staging_dir,
                uninstall_old_first,
            } => {
                tracing::info!(
                    dir = %exe_dir.display(),
                    uninstall_old_first,
                    "applying staged portable update"
                );
                match apply_portable_staged_with_mode(&exe_dir, &staging_dir, uninstall_old_first) {
                    Ok(outcome) => {
                        tracing::info!(?outcome, "portable update swapped successfully");
                        let new_exe = exe_dir.join("nianova-app.exe");
                        let args = vec![
                            "--wait-pid".to_owned(),
                            current_pid().to_string(),
                            "--cleanup-update-artifacts".to_owned(),
                        ];
                        if let Err(err) = spawn_detached(&new_exe, &args, Some(&exe_dir)) {
                            tracing::error!(error = %err, "failed to relaunch updated portable app");
                        }
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to apply portable update");
                    }
                }
            }
        }
    }

    tracing::info!("Nianova exited cleanly");
    Ok(())
}

fn main() -> ExitCode {
    let cli = match parse_cli_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if cli.version {
        println!("nianova {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if let Err(err) = run(cli) {
        eprintln!("Error: {err:#}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use nianova_core::EXT_CORE_ID;
    use nianova_index::ExclusionRuleKind;
    use nianova_store::{AppDataPaths, ExclusionRuleRecord, RunMode};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn native_capture_bridge_forwards_stages_and_target_status() {
        let native = NativeScreenCapture(PlatformScreenCapture);
        let bounds = ScreenRect {
            x: -1100,
            y: -70,
            width: 800,
            height: 640,
        };
        let point = ScreenPoint { x: -640, y: 170 };
        for stage in [WindowRegionStage::Native, WindowRegionStage::Accessibility] {
            assert!(
                native
                    .probe_window_regions(0, bounds, point, stage)
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                native.probe_window_regions(
                    0,
                    ScreenRect {
                        height: 0,
                        ..bounds
                    },
                    point,
                    stage
                ),
                Err(nianova_ext_sdk::NianovaError::InvalidInput(_)),
            ));
        }
        assert_eq!(
            native.scroll_target_status(0, bounds).unwrap(),
            ScrollTargetStatus::Unavailable,
        );
    }

    #[test]
    fn parse_cli_args_handles_valid_flags_and_errors() {
        assert_eq!(
            parse_cli_args(Vec::<&str>::new()).unwrap(),
            CliArgs::default()
        );
        assert_eq!(
            parse_cli_args(["--smoke-test", "--data-dir", r"D:\tmp\nl"]).unwrap(),
            CliArgs {
                data_dir: Some(PathBuf::from(r"D:\tmp\nl")),
                smoke_test: true,
                version: false,
                wait_pid: None,
                cleanup_update_artifacts: false,
            }
        );
        assert_eq!(
            parse_cli_args(["--data-dir=C:\\data", "--version"]).unwrap(),
            CliArgs {
                data_dir: Some(PathBuf::from(r"C:\data")),
                smoke_test: false,
                version: true,
                wait_pid: None,
                cleanup_update_artifacts: false,
            }
        );
        assert_eq!(
            parse_cli_args(["--wait-pid", "9999", "--cleanup-update-artifacts"]).unwrap(),
            CliArgs {
                data_dir: None,
                smoke_test: false,
                version: false,
                wait_pid: Some(9999),
                cleanup_update_artifacts: true,
            }
        );
        assert!(parse_cli_args(["--wait-pid", "not-a-pid"]).is_err());

        assert!(parse_cli_args(["--data-dir"]).is_err());
        assert!(parse_cli_args(["--data-dir", "   "]).is_err());
        assert!(parse_cli_args(["--data-dir="]).is_err());
        assert!(parse_cli_args(["--bogus"]).is_err());
    }

    #[test]
    fn capture_builtin_contributions() {
        use nianova_ext_sdk::{FileCategory, FileEntry, Permission};

        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let mut manager = ExtensionManager::new(storage, EventBus::new());
        manager.set_screen_capture_backend(Arc::new(SmokeScreenCapture));
        manager.set_ocr_backend(Arc::new(SmokeOcrBackend));
        let mut ui = UiContributionRegistry::new();
        registry::register_builtin_extensions(&mut manager, &mut ui, Arc::new(|_, _| Ok(())))
            .unwrap();
        manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

        let capture = manager
            .list_statuses()
            .into_iter()
            .find(|entry| entry.manifest.id == "official.capture")
            .expect("the app registers Capture");
        assert!(capture.enabled && capture.active);
        assert_eq!(
            capture.manifest.permissions,
            [
                Permission::ScreenCapture,
                Permission::Ocr,
                Permission::ClipboardWrite,
                Permission::FileRead,
                Permission::FileOps,
                Permission::GlobalHotkey,
                Permission::Storage,
            ]
        );
        assert!(manager.official_tray_entries().iter().any(|entry| {
            entry.id == "official.capture.tray" && entry.command_id == "official.capture.start"
        }));
        let hotkeys: BTreeMap<_, _> = manager
            .all_hotkey_slots()
            .into_iter()
            .filter(|entry| entry.extension_id == "official.capture")
            .map(|entry| (entry.command_id, entry.current.display()))
            .collect();
        assert_eq!(
            hotkeys,
            BTreeMap::from([
                ("official.capture.pin".into(), "Alt+P".into()),
                ("official.capture.start".into(), "Alt+A".into()),
            ])
        );
        let image = FileEntry {
            id: 1,
            name: "截图.png".into(),
            path: "C:/截图.png".into(),
            parent_dir: "C:/".into(),
            extension: "png".into(),
            category: FileCategory::Image,
            size_bytes: 24,
            modified_ts: 0,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        };
        assert!(
            manager
                .resolved_context_actions_for(&image)
                .2
                .iter()
                .any(|entry| {
                    entry.action.id == "official.capture.pin_image_action"
                        && entry.action.command_id == "official.capture.pin_image"
                })
        );
        assert_eq!(
            ui.window_commands_for("official.capture"),
            [
                "official.capture.pin",
                "official.capture.pin_image",
                "official.capture.start"
            ]
        );
        assert!(
            ui.window_factory_for("official.capture.pin_image")
                .unwrap()
                .requires_payload()
        );
        assert!(
            !ui.window_factory_for("official.capture.pin")
                .unwrap()
                .requires_payload()
        );
        assert!(ui.settings_panel_for("official.capture").is_some());
    }

    #[test]
    fn registry_registers_builtin_modules_and_routes_callbacks() {
        use nianova_ext_calc::{EXT_CALC_ID, SEARCH_PROVIDER_CALC_ID};
        use nianova_ext_clipboard::{
            ACTION_CLIPBOARD_COPY_FILE, CMD_CLIPBOARD_TOGGLE, EXT_CLIPBOARD_ID,
            HOTKEY_CLIPBOARD_TOGGLE,
        };
        use nianova_ext_context_menu::{CMD_COPY_NAME, EXT_CONTEXT_MENU_ID};
        use nianova_ext_preview::EXT_PREVIEW_ID;
        use nianova_ext_sdk::{
            ContextActionSort, ContextMenuPolicy, HostCapability, PreviewContent, SearchQuery,
        };
        use nianova_ext_web_search::{EXT_WEB_SEARCH_ID, SEARCH_PROVIDER_WEB_SEARCH_ID};
        use nianova_ext_win_settings::{EXT_WIN_SETTINGS_ID, SEARCH_PROVIDER_WIN_SETTINGS_ID};

        struct RecordingClipboard(Arc<Mutex<Vec<String>>>);
        impl HostClipboard for RecordingClipboard {
            fn write_text(&self, text: &str) -> nianova_ext_sdk::Result<()> {
                self.0.lock().push(text.to_owned());
                Ok(())
            }
        }

        struct RecordingNotifier(Arc<Mutex<Vec<String>>>);
        impl HostNotifier for RecordingNotifier {
            fn notify(&self, message: &str) {
                self.0.lock().push(message.to_owned());
            }
        }

        struct StubThumbnails(Vec<u8>);
        impl HostThumbnailProvider for StubThumbnails {
            fn thumbnail_png(
                &self,
                _path: &Path,
                _size_px: u32,
            ) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
                Ok(Some(self.0.clone()))
            }
        }

        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let cb: CoreCommandCallback = Arc::new(move |cmd, payload| {
            seen_clone
                .lock()
                .push((cmd.to_owned(), payload.map(str::to_owned)));
            Ok(())
        });
        let copied = Arc::new(Mutex::new(Vec::new()));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let thumb_bytes = vec![0x89, b'P', b'N', b'G', 9, 8, 7];

        let mut manager = ExtensionManager::with_full_services(
            storage,
            EventBus::new(),
            Arc::new(RecordingClipboard(Arc::clone(&copied))),
            Arc::new(RecordingNotifier(Arc::clone(&notices))),
            Arc::new(StubThumbnails(thumb_bytes.clone())),
        );
        let mut ui_contributions = UiContributionRegistry::new();
        registry::register_builtin_extensions(&mut manager, &mut ui_contributions, cb).unwrap();
        manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

        assert!(manager.is_enabled(EXT_CORE_ID));
        assert!(manager.is_enabled(EXT_CALC_ID));
        assert!(manager.is_enabled(EXT_PREVIEW_ID));
        assert!(manager.is_enabled(EXT_CONTEXT_MENU_ID));
        assert!(manager.is_enabled(EXT_CLIPBOARD_ID));
        assert!(manager.is_enabled(EXT_WIN_SETTINGS_ID));
        assert!(manager.is_enabled(EXT_WEB_SEARCH_ID));
        assert!(manager.has_capability(HostCapability::PreviewPanel));
        assert!(manager.has_capability(HostCapability::AdvancedContextMenu));

        // Plugin-owned settings panels registered only for extensions with private settings.
        assert!(ui_contributions.settings_panel_for(EXT_CALC_ID).is_some());
        assert!(
            ui_contributions
                .settings_panel_for(EXT_WEB_SEARCH_ID)
                .is_some()
        );
        assert!(
            ui_contributions
                .settings_panel_for(EXT_PREVIEW_ID)
                .is_some()
        );
        assert!(
            ui_contributions
                .settings_panel_for(EXT_CLIPBOARD_ID)
                .is_some()
        );
        assert_eq!(
            ui_contributions.window_commands_for(EXT_CLIPBOARD_ID),
            vec![CMD_CLIPBOARD_TOGGLE.to_owned()]
        );
        assert!(
            manager
                .all_hotkey_slots()
                .iter()
                .any(|s| s.id == HOTKEY_CLIPBOARD_TOGGLE && s.default.display() == "Alt+V")
        );
        assert!(
            ui_contributions
                .settings_panel_for(EXT_CONTEXT_MENU_ID)
                .is_none()
        );

        // Core callback
        manager.execute_command(CMD_SETTINGS_OPEN, None).unwrap();
        assert_eq!(*seen.lock(), vec![(CMD_SETTINGS_OPEN.to_owned(), None)]);

        // Calculator evaluates, copies silently via clipboard, and explicitly emits feedback.
        let calc_provider = manager
            .search_providers()
            .into_iter()
            .find(|p| p.id() == SEARCH_PROVIDER_CALC_ID)
            .expect("calc search provider registered");
        let calc_items = calc_provider.query(&SearchQuery {
            text: "1280*0.85".into(),
            category: FileCategory::All,
            limit: 10,
        });
        assert_eq!(calc_items[0].title, "= 1088");
        manager
            .execute_command(
                calc_items[0].command_id.as_deref().unwrap(),
                calc_items[0].payload.as_deref(),
            )
            .unwrap();

        // Preview supports simple text, chunked text stream, image thumbnails, and skips complex formats.
        let txt_path = dir.path().join("demo.txt");
        fs::write(&txt_path, "hello nianova").unwrap();
        let txt_entry = build_file_entry_from_path(&txt_path.to_string_lossy());
        assert_eq!(
            manager.preview_for(&txt_entry).unwrap(),
            Some(PreviewContent::Text {
                text: "hello nianova".into(),
                language: Some("Text".into()),
            })
        );
        let text_stream = manager
            .preview_provider_for(&txt_entry)
            .unwrap()
            .open_text_stream(&txt_entry)
            .unwrap()
            .expect("expected chunked text stream for demo.txt");
        let chunk = text_stream.read_chunk(0, 64).unwrap();
        assert_eq!(chunk.text, "hello nianova");
        assert!(chunk.eof);

        let png_path = dir.path().join("thumb.png");
        let mut png_header = vec![0u8; 24];
        png_header[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png_header[12..16].copy_from_slice(b"IHDR");
        png_header[16..20].copy_from_slice(&32u32.to_be_bytes());
        png_header[20..24].copy_from_slice(&16u32.to_be_bytes());
        fs::write(&png_path, png_header).unwrap();
        let png_entry = build_file_entry_from_path(&png_path.to_string_lossy());
        assert_eq!(
            manager.preview_for(&png_entry).unwrap(),
            Some(PreviewContent::ImageThumbnail {
                png_bytes: thumb_bytes,
                width: Some(32),
                height: Some(16),
                path: png_entry.path.clone(),
            })
        );

        let pdf_entry = build_file_entry_from_path(&dir.path().join("doc.pdf").to_string_lossy());
        assert_eq!(manager.preview_for(&pdf_entry).unwrap(), None);

        // Context menu returns 5 core + 4 advanced (3 context-menu + 1 clipboard copy_file) and respects host policy pinning.
        let (core, pinned, grouped) = manager.resolved_context_actions_for(&txt_entry);
        assert_eq!(core.len(), 5);
        assert!(pinned.is_empty());
        assert_eq!(grouped.len(), 4);
        assert!(
            grouped
                .iter()
                .any(|a| a.action.id == ACTION_CLIPBOARD_COPY_FILE)
        );
        manager.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: vec![CMD_COPY_NAME.into()],
            sort_mode: ContextActionSort::Order,
        });
        let (_, pinned, grouped) = manager.resolved_context_actions_for(&txt_entry);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].action.id, CMD_COPY_NAME);
        assert_eq!(grouped.len(), 3);
        manager
            .execute_command(CMD_COPY_NAME, Some(&txt_entry.path))
            .unwrap();
        assert_eq!(*copied.lock(), vec!["1088", "demo.txt"]);
        assert_eq!(*notices.lock(), vec!["已复制：1088", "已复制：demo.txt"]);

        // Disabling each module leaves the others unaffected
        manager.set_enabled(EXT_CALC_ID, false).unwrap();
        let providers = manager.search_providers();
        assert!(!providers.iter().any(|p| p.id() == SEARCH_PROVIDER_CALC_ID));
        assert!(
            providers
                .iter()
                .any(|p| p.id() == SEARCH_PROVIDER_WIN_SETTINGS_ID)
        );
        assert!(
            providers
                .iter()
                .any(|p| p.id() == SEARCH_PROVIDER_WEB_SEARCH_ID)
        );
        assert!(manager.preview_for(&txt_entry).unwrap().is_some());
        let (_, pinned, grouped) = manager.resolved_context_actions_for(&txt_entry);
        assert_eq!(pinned.len() + grouped.len(), 4);

        manager.set_enabled(EXT_CONTEXT_MENU_ID, false).unwrap();
        assert!(!manager.has_capability(HostCapability::AdvancedContextMenu));
        let (core, pinned, grouped) = manager.resolved_context_actions_for(&txt_entry);
        assert_eq!(core.len(), 5);
        assert!(pinned.is_empty());
        assert!(grouped.is_empty());
        assert!(manager.preview_for(&txt_entry).unwrap().is_some());

        manager.set_enabled(EXT_PREVIEW_ID, false).unwrap();
        assert!(!manager.has_capability(HostCapability::PreviewPanel));
        assert_eq!(manager.preview_for(&txt_entry).unwrap(), None);

        // Re-enabling restores all three cleanly
        manager.set_enabled(EXT_CALC_ID, true).unwrap();
        manager.set_enabled(EXT_CONTEXT_MENU_ID, true).unwrap();
        manager.set_enabled(EXT_PREVIEW_ID, true).unwrap();
        assert!(manager.has_capability(HostCapability::PreviewPanel));
        assert!(manager.has_capability(HostCapability::AdvancedContextMenu));
        let providers = manager.search_providers();
        assert_eq!(
            providers
                .iter()
                .filter(|p| p.id() == SEARCH_PROVIDER_CALC_ID)
                .count(),
            1
        );
        assert_eq!(
            providers
                .iter()
                .filter(|p| p.id() == SEARCH_PROVIDER_WIN_SETTINGS_ID)
                .count(),
            1
        );
        assert_eq!(
            providers
                .iter()
                .filter(|p| p.id() == SEARCH_PROVIDER_WEB_SEARCH_ID)
                .count(),
            1
        );
        assert_eq!(providers.len(), 3);
        let (_, pinned, grouped) = manager.resolved_context_actions_for(&txt_entry);
        assert_eq!(pinned.len(), 1);
        assert_eq!(grouped.len(), 3);
        assert!(manager.preview_for(&txt_entry).unwrap().is_some());

        // Newly built-in search providers (win-settings, web-search) also follow enable/disable idempotency.
        manager.set_enabled(EXT_WIN_SETTINGS_ID, false).unwrap();
        manager.set_enabled(EXT_WEB_SEARCH_ID, false).unwrap();
        let providers = manager.search_providers();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id(), SEARCH_PROVIDER_CALC_ID);

        manager.set_enabled(EXT_WIN_SETTINGS_ID, true).unwrap();
        manager.set_enabled(EXT_WEB_SEARCH_ID, true).unwrap();
        let providers = manager.search_providers();
        assert_eq!(providers.len(), 3);
        assert_eq!(
            providers
                .iter()
                .filter(|p| p.id() == SEARCH_PROVIDER_WIN_SETTINGS_ID)
                .count(),
            1
        );
        assert_eq!(
            providers
                .iter()
                .filter(|p| p.id() == SEARCH_PROVIDER_WEB_SEARCH_ID)
                .count(),
            1
        );
    }

    #[test]
    fn phase_b_builtin_search_extensions_default_deps_exclude_gpui_kit() {
        for pkg in ["nianova-ext-win-settings", "nianova-ext-web-search"] {
            let output = std::process::Command::new(env!("CARGO"))
                .args(["tree", "--offline", "-p", pkg, "--edges", "normal"])
                .env("CARGO_TERM_COLOR", "never")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .output()
                .expect("run cargo tree");
            assert!(
                output.status.success(),
                "cargo tree failed for {pkg}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                !stdout.contains("gpui-kit") && !stdout.contains("gpui-fast"),
                "{pkg} default dependency graph must not include gpui:\n{stdout}"
            );
        }
    }

    #[test]
    fn discovery_default_scope_preserves_explicit_roots() {
        let settings = AppSettings::default();
        let locations = nianova_platform::DefaultSearchLocations {
            user_roots: vec![PathBuf::from("D:/Personal")],
            install_roots: vec![PathBuf::from("D:/Installed")],
            ..Default::default()
        };
        let scope = nianova_ui::runtime::resolve_search_scope(&settings, &locations);
        assert!(settings.index_roots.is_empty());
        assert_eq!(scope.file_roots, locations.user_roots);
        assert_eq!(scope.apps.install_roots, locations.install_roots);
    }

    #[test]
    fn saved_empty_custom_roots_stay_empty() {
        let dir = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_owned(),
        })
        .unwrap();
        let mut settings = AppSettings::load(&storage).unwrap();
        assert!(settings.index_roots.is_empty());
        settings.index_roots.clear();
        settings.save(&storage).unwrap();
        let next = AppSettings::load(&storage).unwrap();
        assert!(next.index_roots.is_empty());
    }

    #[test]
    fn browse_release_contract() {
        use nianova_index::browse::BrowseRequest;
        use nianova_index::client::RankedQuery;
        use nianova_index::ranking::RankingContext;
        let tmp = TempDir::new().unwrap();
        for i in 0..1205 {
            std::fs::write(tmp.path().join(format!("fixture-{i:04}.txt")), b"content").unwrap();
        }
        let settings = AppSettings::default();
        let locations = nianova_platform::DefaultSearchLocations {
            user_roots: vec![tmp.path().to_owned()],
            ..Default::default()
        };
        let scope = nianova_ui::runtime::resolve_search_scope(&settings, &locations);
        assert_eq!(scope.file_roots, vec![tmp.path().to_owned()]);
        let engine = HybridIndexEngine::new(Default::default(), None).unwrap();
        engine.apply_roots(scope.file_roots);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while engine.stats().is_scanning {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut request = BrowseRequest {
            category: nianova_ext_sdk::FileCategory::All,
            page_size: 100,
            cursor: None,
        };
        let mut paths = std::collections::HashSet::new();
        loop {
            let page = engine.browse(&request, engine.next_query_gen()).unwrap();
            for item in page.items {
                assert!(paths.insert(item.file_entry.unwrap().path));
            }
            request.cursor = page.next_cursor;
            if request.cursor.is_none() {
                break;
            }
        }
        assert_eq!(paths.len(), 1205);
        let search = |limit| {
            let query = RankedQuery {
                query: "fixture".into(),
                category: nianova_ext_sdk::FileCategory::All,
                limit,
                context: Arc::new(RankingContext::default()),
            };
            engine
                .search_ranked(&query, engine.next_query_gen())
                .unwrap()
                .0
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(search(50), search(200)[..50]);
    }

    #[test]
    fn shutdown_joins_writer_before_flushing_pending_cache_deletion() {
        let dir = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_owned(),
        })
        .unwrap();
        let store: Arc<dyn BlobStore> = Arc::from(
            storage
                .blobs(StorageBucket::Cache, INDEX_CACHE_NAMESPACE)
                .unwrap(),
        );
        store.put(INDEX_SNAPSHOT_KEY, b"obsolete").unwrap();
        let engine = Arc::new(HybridIndexEngine::new(Default::default(), None).unwrap());
        let writer = spawn_snapshot_writer(&engine, store.clone()).unwrap();
        engine.start_full_scan(vec![]);
        engine.stop();
        writer.join().unwrap();
        save_index_snapshot_once(&engine, store.as_ref());
        assert!(!engine.is_snapshot_dirty());
        assert!(store.get(&snapshot_ref()).unwrap().is_none());
    }

    #[test]
    fn ranked_search_release_contract() {
        use nianova_index::{ExclusionConfig, ExclusionRule, LauncherApp, ranked_page::*};
        let tmp = TempDir::new().unwrap();
        let images = tmp.path().join("ignored");
        fs::create_dir(&images).unwrap();
        for n in 0..1205 {
            fs::write(tmp.path().join(format!("Report-{n:04}.txt")), []).unwrap();
        }
        fs::write(images.join("Report-ignored.txt"), []).unwrap();
        let config = ExclusionConfig {
            rules: vec![ExclusionRule {
                id: "hidden-report".into(),
                kind: ExclusionRuleKind::Directory,
                pattern: images.to_string_lossy().into_owned(),
                enabled: true,
                source_pack: None,
            }],
            ..Default::default()
        };
        let engine = HybridIndexEngine::new(config, None).unwrap();
        engine.set_launcher_apps(vec![LauncherApp::Shell {
            aumid: "Reports.Test!App".into(),
            display_name: "Report".into(),
            activity_ts: 0,
            install_dir: None,
            target_path: None,
        }]);
        engine.apply_roots(vec![tmp.path().to_owned()]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while engine.stats().is_scanning && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(engine.stats().file_count, 1205);
        let mut req = RankedPageRequest {
            query: "report".into(),
            category: FileCategory::All,
            page_size: 100,
            context: Default::default(),
            session_id: 1,
            cursor: None,
        };
        let first = engine
            .search_ranked_page(&req, engine.next_query_gen())
            .unwrap();
        assert_eq!(first.counts.all, 1206);
        let quick = engine
            .search_ranked(
                &nianova_index::client::RankedQuery {
                    query: req.query.clone(),
                    category: req.category,
                    limit: 50,
                    context: req.context.clone(),
                },
                engine.next_query_gen(),
            )
            .unwrap();
        assert_eq!(&first.items[..50], quick.0.as_slice());
        assert!(
            nianova_index::ranked_title_highlights("report", &first.items)
                .iter()
                .all(|r| r.as_slice() == std::slice::from_ref(&(0..6)))
        );
        req.cursor = first.next_cursor;
        engine.apply_roots(vec![]);
        assert!(matches!(
            engine.search_ranked_page(&req, engine.next_query_gen()),
            Err(nianova_index::browse::BrowseError::CursorInvalid)
        ));
    }

    #[test]
    fn preset_exclusions_seed_once_and_respect_cleared_state() {
        use nianova_index::preset_rule_packs;

        let dir = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        })
        .unwrap();

        let settings = AppSettings {
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: Some(4096),
            ..AppSettings::default()
        };

        // Fresh DB seeds built-in presets exactly once.
        assert!(seed_preset_exclusions_if_needed(&storage).unwrap());
        let cfg = load_exclusion_config(&storage, &settings);
        assert!(!cfg.exclude_hidden);
        assert!(cfg.exclude_system);
        assert_eq!(cfg.max_file_size_bytes, Some(4096));
        assert_eq!(cfg.rules.len(), preset_rule_packs().len());

        // User intentionally clears all rules; subsequent startup must NOT re-seed.
        storage.db().replace_exclusion_rules(&[]).unwrap();
        assert!(!seed_preset_exclusions_if_needed(&storage).unwrap());
        assert!(load_exclusion_config(&storage, &settings).rules.is_empty());

        let runtime = nianova_ui::runtime::effective_exclusions(
            &storage,
            load_exclusion_config(&storage, &settings),
        );
        let matcher = nianova_index::ExclusionMatcher::compile(&runtime).unwrap();
        for path in ["cache/index/fallback-snapshot.bin", "logs/nianova.log"] {
            assert!(matcher.should_exclude_file(
                &dir.path().join(path),
                "test",
                "",
                1,
                false,
                false
            ));
        }
        assert!(!matcher.should_exclude_file(
            &dir.path().join("cache/user.txt"),
            "user.txt",
            "txt",
            1,
            false,
            false
        ));
        assert!(storage.db().list_exclusion_rules().unwrap().is_empty());

        // Legacy unseeded DB with custom rules preserves them and marks seeded.
        let legacy_dir = TempDir::new().unwrap();
        let legacy = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: legacy_dir.path().to_path_buf(),
        })
        .unwrap();
        legacy
            .db()
            .replace_exclusion_rules(&[ExclusionRuleRecord {
                id: "r1".into(),
                kind: "ext".into(),
                pattern: "tmp".into(),
                enabled: true,
                source_pack: Some("cache".into()),
                created_at: 1,
            }])
            .unwrap();
        assert!(!seed_preset_exclusions_if_needed(&legacy).unwrap());
        let legacy_cfg = load_exclusion_config(&legacy, &settings);
        assert_eq!(legacy_cfg.rules.len(), 1);
        assert_eq!(legacy_cfg.rules[0].kind, ExclusionRuleKind::Extension);
        assert_eq!(legacy_cfg.rules[0].pattern, "tmp");
    }

    #[test]
    fn build_file_entry_from_path_populates_metadata() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        fs::write(&file, b"# hi").unwrap();

        let entry = build_file_entry_from_path(&file.to_string_lossy());
        assert_eq!(entry.name, "notes.md");
        assert_eq!(entry.extension, "md");
        assert_eq!(entry.category, FileCategory::Document);
        assert!(!entry.is_dir);

        let dir_entry = build_file_entry_from_path(&dir.path().to_string_lossy());
        assert!(dir_entry.is_dir);
        assert_eq!(dir_entry.category, FileCategory::Folder);
    }
}
