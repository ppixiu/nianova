//! Extension host, contribution registries, capability gates, and transactional lifecycle manager.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    ActionGroup, BlobRef, CapturedRegionFrame, ClipboardPayload, ClipboardReadResult,
    ClipboardSubscription, CommandContribution, ContextActionContribution, ContextActionSort,
    ContextMenuPolicy, ExtBlobBucket, ExtensionHost, ExtensionKind, ExtensionManifest,
    ExtensionStorage, FileChunkRead, FileEntry, FilePrefixRead, HostCapability, HostClipboard,
    HostClipboardMonitor, HostFileExporter, HostFileReader, HostNotifier, HostOcr,
    HostRegionCaptureSession, HostScreenCapture, HostShellLauncher, HostThumbnailProvider,
    HotkeyContribution, HotkeySlotInfo, HotkeySpec, InstalledBrowserInfo, NianovaError,
    NianovaExtension, OcrEngineInfo, OcrRequest, OcrResult, OcrStatusSubscription, Permission,
    PluginContributionSummary, PreviewContent, PreviewProvider, PreviewProviderInfo,
    ResolvedContextAction, Result, ScreenPoint, ScreenRect, ScreenSnapshot, ScrollTargetStatus,
    SearchProvider, SettingField, TrayEntryContribution, WindowRegion, WindowRegionStage,
    validate_namespaced_id,
};
use nianova_store::{AppStorage, write_atomic};
use parking_lot::Mutex;

use crate::events::{CoreEvent, EventBus};
use crate::hotkeys::{HotkeyBinding, HotkeyManager};

/// Public runtime status snapshot for an extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub manifest: ExtensionManifest,
    pub enabled: bool,
    pub active: bool,
    pub last_error: Option<String>,
}

fn normalize_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn custom_specificity(candidate: &PreviewProviderInfo, normalized_ext: &str) -> u8 {
    if !normalized_ext.is_empty()
        && candidate
            .supported_extensions
            .iter()
            .any(|e| normalize_ext(e) == normalized_ext)
    {
        20
    } else {
        10
    }
}

struct UnavailableClipboard;

impl HostClipboard for UnavailableClipboard {
    fn write_text(&self, _text: &str) -> Result<()> {
        Err(NianovaError::Platform(
            "clipboard service unavailable".into(),
        ))
    }
}

struct UnavailableThumbnailProvider;

impl HostThumbnailProvider for UnavailableThumbnailProvider {
    fn thumbnail_png(&self, _path: &Path, _size_px: u32) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

fn ensure_capture_active(ext_id: &str, active: &AtomicBool) -> Result<()> {
    if active.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} is not active"
        )))
    }
}

struct PermissionCheckedRegionSession {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Box<dyn HostRegionCaptureSession>,
}

impl HostRegionCaptureSession for PermissionCheckedRegionSession {
    fn grab_frame(&mut self) -> Result<CapturedRegionFrame> {
        ensure_capture_active(&self.ext_id, &self.active)?;
        let result = self.inner.grab_frame();
        ensure_capture_active(&self.ext_id, &self.active)?;
        result
    }

    fn next_frame(&mut self, timeout: std::time::Duration) -> Result<Option<CapturedRegionFrame>> {
        ensure_capture_active(&self.ext_id, &self.active)?;
        let result = self.inner.next_frame(timeout);
        ensure_capture_active(&self.ext_id, &self.active)?;
        result
    }

    fn reset_stream(&mut self, streaming: bool) -> Result<()> {
        ensure_capture_active(&self.ext_id, &self.active)?;
        self.inner.reset_stream(streaming)
    }
}

struct PermissionCheckedScreenCapture {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostScreenCapture>,
}

impl PermissionCheckedScreenCapture {
    fn ensure_active(&self) -> Result<()> {
        ensure_capture_active(&self.ext_id, &self.active)
    }
}

impl HostScreenCapture for PermissionCheckedScreenCapture {
    fn capture_desktop(&self) -> Result<ScreenSnapshot> {
        self.ensure_active()?;
        let result = self.inner.capture_desktop();
        self.ensure_active()?;
        result
    }

    fn detect_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
    ) -> Result<Vec<ScreenRect>> {
        self.ensure_active()?;
        let result = self.inner.detect_window_regions(window_id, window_bounds);
        self.ensure_active()?;
        result
    }

    fn probe_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
        point: ScreenPoint,
        stage: WindowRegionStage,
    ) -> Result<Vec<WindowRegion>> {
        self.ensure_active()?;
        let result = self
            .inner
            .probe_window_regions(window_id, window_bounds, point, stage);
        self.ensure_active()?;
        result
    }

    fn scroll_target_status(
        &self,
        window_id: u64,
        region: ScreenRect,
    ) -> Result<ScrollTargetStatus> {
        self.ensure_active()?;
        let result = self.inner.scroll_target_status(window_id, region);
        self.ensure_active()?;
        result
    }

    fn start_region_session(
        &self,
        monitor_id: u64,
        region: ScreenRect,
    ) -> Result<Box<dyn HostRegionCaptureSession>> {
        self.ensure_active()?;
        let inner = self.inner.start_region_session(monitor_id, region);
        self.ensure_active()?;
        Ok(Box::new(PermissionCheckedRegionSession {
            ext_id: self.ext_id.clone(),
            active: Arc::clone(&self.active),
            inner: inner?,
        }))
    }

    fn scroll_region(
        &self,
        window_id: u64,
        region: ScreenRect,
        wheel_delta: i32,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<RegionScroll> {
        self.ensure_active()?;
        let active = Arc::clone(&self.active);
        let result = self.inner.scroll_region(
            window_id,
            region,
            wheel_delta,
            Arc::new(move || active.load(Ordering::Acquire) && is_current()),
        );
        self.ensure_active()?;
        result
    }

    fn scroll_wheel_at(&self, point: ScreenPoint, wheel_delta: i32) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.scroll_wheel_at(point, wheel_delta);
        self.ensure_active()?;
        result
    }
}

fn checked_screen_capture_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    backend: Option<&Arc<dyn HostScreenCapture>>,
) -> Result<Arc<dyn HostScreenCapture>> {
    if !permissions.contains(&Permission::ScreenCapture) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::ScreenCapture"
        )));
    }
    if !active.load(Ordering::Acquire) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} is not active"
        )));
    }
    let inner = backend
        .ok_or_else(|| NianovaError::Platform("screen capture service unavailable".into()))?;
    Ok(Arc::new(PermissionCheckedScreenCapture {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        inner: Arc::clone(inner),
    }))
}

struct PermissionCheckedOcr {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostOcr>,
}

impl PermissionCheckedOcr {
    fn ensure_active(&self) -> Result<()> {
        if self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        Err(NianovaError::PermissionDenied(format!(
            "extension {} is not active",
            self.ext_id
        )))
    }
}

impl HostOcr for PermissionCheckedOcr {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        if !self.active.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.inner.list_engines()
    }

    fn recognize(&self, request: OcrRequest) -> Result<OcrResult> {
        self.ensure_active()?;
        let result = self.inner.recognize(request);
        self.ensure_active()?;
        result
    }

    fn start_model_download(&self, engine_id: &str) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.start_model_download(engine_id);
        self.ensure_active()?;
        result
    }

    fn cancel_model_download(&self, engine_id: &str) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.cancel_model_download(engine_id);
        self.ensure_active()?;
        result
    }

    fn delete_model(&self, engine_id: &str) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.delete_model(engine_id);
        self.ensure_active()?;
        result
    }

    fn subscribe_status(
        &self,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<OcrStatusSubscription> {
        self.ensure_active()?;
        let subscription = self.inner.subscribe_status(on_change);
        self.ensure_active()?;
        subscription
    }
}

fn checked_ocr_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    backend: Option<&Arc<dyn HostOcr>>,
) -> Result<Arc<dyn HostOcr>> {
    if !permissions.contains(&Permission::Ocr) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::Ocr"
        )));
    }
    if !active.load(Ordering::Acquire) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} is not active"
        )));
    }
    let inner = backend.ok_or_else(|| NianovaError::Platform("ocr service unavailable".into()))?;
    Ok(Arc::new(PermissionCheckedOcr {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        inner: Arc::clone(inner),
    }))
}

struct PermissionCheckedShellLauncher {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostShellLauncher>,
}

impl PermissionCheckedShellLauncher {
    fn ensure_active(&self) -> Result<()> {
        if self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        Err(NianovaError::PermissionDenied(format!(
            "extension {} is not active",
            self.ext_id
        )))
    }
}

impl HostShellLauncher for PermissionCheckedShellLauncher {
    fn open_shell_target(
        &self,
        target: &str,
        args: Option<&str>,
        run_as_admin: bool,
    ) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.open_shell_target(target, args, run_as_admin);
        self.ensure_active()?;
        result
    }

    fn open_url(&self, url: &str, browser_exe: Option<&str>) -> Result<()> {
        self.ensure_active()?;
        let result = self.inner.open_url(url, browser_exe);
        self.ensure_active()?;
        result
    }

    fn list_browsers(&self) -> Vec<InstalledBrowserInfo> {
        if !self.active.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.inner.list_browsers()
    }

    fn system_tool_exists(&self, rel_name: &str) -> bool {
        self.active.load(Ordering::Acquire) && self.inner.system_tool_exists(rel_name)
    }
}

fn checked_shell_launcher_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    backend: Option<&Arc<dyn HostShellLauncher>>,
) -> Result<Arc<dyn HostShellLauncher>> {
    if !permissions.contains(&Permission::FileOps) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::FileOps"
        )));
    }
    if !active.load(Ordering::Acquire) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} is not active"
        )));
    }
    let inner = backend
        .ok_or_else(|| NianovaError::Platform("shell launcher service unavailable".into()))?;
    Ok(Arc::new(PermissionCheckedShellLauncher {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        inner: Arc::clone(inner),
    }))
}

struct PermissionCheckedFileExporter {
    ext_id: String,
    active: Arc<AtomicBool>,
}

impl HostFileExporter for PermissionCheckedFileExporter {
    fn write_export(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        write_atomic(path, bytes)
    }
}

fn checked_file_exporter_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
) -> Result<Arc<dyn HostFileExporter>> {
    if !permissions.contains(&Permission::FileOps) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::FileOps"
        )));
    }
    if !active.load(Ordering::Acquire) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} is not active"
        )));
    }
    Ok(Arc::new(PermissionCheckedFileExporter {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
    }))
}

struct EventBusNotifier(EventBus);

impl HostNotifier for EventBusNotifier {
    fn notify(&self, message: &str) {
        self.0
            .publish(&CoreEvent::StatusMessage(message.to_owned()));
    }
}

struct LocalHostFileReader;

impl HostFileReader for LocalHostFileReader {
    fn file_size(&self, path: &Path) -> Result<u64> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(NianovaError::InvalidInput(
                "target path is not a regular file".into(),
            ));
        }
        Ok(meta.len())
    }

    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<FilePrefixRead> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(NianovaError::InvalidInput(
                "target path is not a regular file".into(),
            ));
        }
        let read_cap = max_bytes.saturating_add(1) as u64;
        let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
        file.take(read_cap).read_to_end(&mut bytes)?;
        let truncated = bytes.len() > max_bytes;
        if truncated {
            bytes.truncate(max_bytes);
        }
        Ok(FilePrefixRead { bytes, truncated })
    }

    fn read_chunk(&self, path: &Path, offset: u64, max_bytes: usize) -> Result<FileChunkRead> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(NianovaError::InvalidInput(
                "target path is not a regular file".into(),
            ));
        }
        let total_size = meta.len();
        if offset >= total_size || max_bytes == 0 {
            return Ok(FileChunkRead {
                bytes: Vec::new(),
                offset,
                total_size,
                eof: offset >= total_size,
            });
        }
        file.seek(SeekFrom::Start(offset))?;
        let read_cap = (max_bytes as u64).saturating_add(1);
        let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
        file.take(read_cap).read_to_end(&mut bytes)?;
        let has_more = bytes.len() > max_bytes;
        if has_more {
            bytes.truncate(max_bytes);
        }
        let end_offset = offset.saturating_add(bytes.len() as u64);
        let eof = !has_more || end_offset >= total_size;
        Ok(FileChunkRead {
            bytes,
            offset,
            total_size,
            eof,
        })
    }
}

struct PermissionCheckedStorage {
    permitted: bool,
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn ExtensionStorage>,
}

impl PermissionCheckedStorage {
    fn ensure_active(&self) -> Result<()> {
        if !self.permitted {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} lacks Permission::Storage",
                self.ext_id
            )));
        }
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        Ok(())
    }
}

impl ExtensionStorage for PermissionCheckedStorage {
    fn get_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>> {
        self.ensure_active()?;
        self.inner.get_setting_json(key)
    }

    fn set_setting_json(&self, key: &str, value: serde_json::Value) -> Result<()> {
        self.ensure_active()?;
        self.inner.set_setting_json(key, value)
    }

    fn remove_setting(&self, key: &str) -> Result<()> {
        self.ensure_active()?;
        self.inner.remove_setting(key)
    }

    fn put_blob(&self, bucket: ExtBlobBucket, key: &str, bytes: &[u8]) -> Result<BlobRef> {
        self.ensure_active()?;
        self.inner.put_blob(bucket, key, bytes)
    }

    fn get_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        self.ensure_active()?;
        self.inner.get_blob(blob)
    }

    fn delete_blob(&self, blob: &BlobRef) -> Result<()> {
        self.ensure_active()?;
        self.inner.delete_blob(blob)
    }
}

struct PermissionCheckedClipboard {
    ext_id: String,
    active: Arc<AtomicBool>,
    can_read: bool,
    can_write: bool,
    inner: Arc<dyn HostClipboard>,
}

impl PermissionCheckedClipboard {
    fn ensure_write(&self) -> Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        if !self.can_write {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} lacks Permission::ClipboardWrite",
                self.ext_id
            )));
        }
        Ok(())
    }

    fn ensure_read(&self) -> Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        if !self.can_read {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} lacks Permission::ClipboardRead",
                self.ext_id
            )));
        }
        Ok(())
    }
}

impl HostClipboard for PermissionCheckedClipboard {
    fn write_text(&self, text: &str) -> Result<()> {
        self.ensure_write()?;
        self.inner.write_text(text)
    }

    fn write_payload(&self, payload: &ClipboardPayload) -> Result<u32> {
        self.ensure_write()?;
        self.inner.write_payload(payload)
    }

    fn read_current(&self) -> Result<ClipboardReadResult> {
        self.ensure_read()?;
        self.inner.read_current()
    }

    fn sequence_number(&self) -> u32 {
        if !self.active.load(Ordering::Acquire) || !self.can_read {
            return 0;
        }
        self.inner.sequence_number()
    }

    fn capture_foreground_window(&self) -> Option<isize> {
        if !self.active.load(Ordering::Acquire) || !self.can_write {
            return None;
        }
        self.inner.capture_foreground_window()
    }

    fn paste_to_target(&self, target_hwnd: Option<isize>) -> Result<bool> {
        self.ensure_write()?;
        self.inner.paste_to_target(target_hwnd)
    }
}

struct PermissionCheckedFileReader {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostFileReader>,
}

impl HostFileReader for PermissionCheckedFileReader {
    fn file_size(&self, path: &Path) -> Result<u64> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        self.inner.file_size(path)
    }

    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<FilePrefixRead> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        self.inner.read_prefix(path, max_bytes)
    }

    fn read_chunk(&self, path: &Path, offset: u64, max_bytes: usize) -> Result<FileChunkRead> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        self.inner.read_chunk(path, offset, max_bytes)
    }
}

struct PermissionCheckedThumbnailProvider {
    ext_id: String,
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostThumbnailProvider>,
}

impl HostThumbnailProvider for PermissionCheckedThumbnailProvider {
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
        if !self.active.load(Ordering::Acquire) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} is not active",
                self.ext_id
            )));
        }
        self.inner.thumbnail_png(path, size_px)
    }
}

struct ScopedNotifier {
    active: Arc<AtomicBool>,
    inner: Arc<dyn HostNotifier>,
}

impl HostNotifier for ScopedNotifier {
    fn notify(&self, message: &str) {
        if self.active.load(Ordering::Acquire) {
            self.inner.notify(message);
        }
    }
}

fn checked_clipboard_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    inner: &Arc<dyn HostClipboard>,
) -> Result<Arc<dyn HostClipboard>> {
    if !permissions.contains(&Permission::ClipboardWrite) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::ClipboardWrite"
        )));
    }
    Ok(Arc::new(PermissionCheckedClipboard {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        can_read: false,
        can_write: true,
        inner: Arc::clone(inner),
    }))
}

fn checked_clipboard_reader_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    inner: &Arc<dyn HostClipboard>,
) -> Result<Arc<dyn HostClipboard>> {
    if !permissions.contains(&Permission::ClipboardRead) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::ClipboardRead"
        )));
    }
    Ok(Arc::new(PermissionCheckedClipboard {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        can_read: true,
        can_write: false,
        inner: Arc::clone(inner),
    }))
}

fn checked_file_reader_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    inner: &Arc<dyn HostFileReader>,
) -> Result<Arc<dyn HostFileReader>> {
    if !permissions.contains(&Permission::FileRead) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::FileRead"
        )));
    }
    Ok(Arc::new(PermissionCheckedFileReader {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        inner: Arc::clone(inner),
    }))
}

fn checked_thumbnail_provider_for(
    ext_id: &str,
    permissions: &HashSet<Permission>,
    active: &Arc<AtomicBool>,
    inner: &Arc<dyn HostThumbnailProvider>,
) -> Result<Arc<dyn HostThumbnailProvider>> {
    if !permissions.contains(&Permission::FileRead) {
        return Err(NianovaError::PermissionDenied(format!(
            "extension {ext_id} lacks Permission::FileRead"
        )));
    }
    Ok(Arc::new(PermissionCheckedThumbnailProvider {
        ext_id: ext_id.to_owned(),
        active: Arc::clone(active),
        inner: Arc::clone(inner),
    }))
}

type SharedClipboardSub = Arc<Mutex<Option<ClipboardSubscription>>>;

#[derive(Default)]
struct OwnedContributions {
    command_ids: Vec<String>,
    search_provider_ids: Vec<String>,
    context_action_ids: Vec<String>,
    preview_provider_ids: Vec<String>,
    tray_entry_ids: Vec<String>,
    settings_schema_ext_id: Option<String>,
    capabilities: Vec<HostCapability>,
    clipboard_subs: Vec<SharedClipboardSub>,
}

impl OwnedContributions {
    fn cancel_subscriptions(&mut self) {
        for slot in self.clipboard_subs.drain(..) {
            let _ = slot.lock().take();
        }
    }
}

#[derive(Default)]
struct ContributionRegistries {
    commands: BTreeMap<String, (String, CommandContribution)>,
    search_providers: BTreeMap<String, (String, Arc<dyn SearchProvider>)>,
    context_actions: BTreeMap<String, (String, ContextActionContribution)>,
    preview_providers: BTreeMap<String, (String, Arc<dyn PreviewProvider>)>,
    tray_entries: BTreeMap<String, (String, TrayEntryContribution)>,
    settings_schemas: BTreeMap<String, Vec<SettingField>>,
    capabilities: BTreeMap<HostCapability, String>,
}

impl ContributionRegistries {
    fn remove_owned(&mut self, owned: &OwnedContributions) {
        for id in &owned.command_ids {
            self.commands.remove(id);
        }
        for id in &owned.search_provider_ids {
            self.search_providers.remove(id);
        }
        for id in &owned.context_action_ids {
            self.context_actions.remove(id);
        }
        for id in &owned.preview_provider_ids {
            self.preview_providers.remove(id);
        }
        for id in &owned.tray_entry_ids {
            self.tray_entries.remove(id);
        }
        if let Some(ext_id) = &owned.settings_schema_ext_id {
            self.settings_schemas.remove(ext_id);
        }
        for cap in &owned.capabilities {
            self.capabilities.remove(cap);
        }
    }
}

struct ExtensionRecord {
    ext: Arc<dyn NianovaExtension>,
    permissions: HashSet<Permission>,
    storage: Arc<dyn ExtensionStorage>,
    active_flag: Arc<AtomicBool>,
    enabled: bool,
    active: bool,
    last_error: Option<String>,
    owned: OwnedContributions,
}

impl ExtensionRecord {
    fn scoped_storage(&self) -> Arc<PermissionCheckedStorage> {
        Arc::new(PermissionCheckedStorage {
            permitted: self.permissions.contains(&Permission::Storage),
            ext_id: self.ext.manifest().id.clone(),
            active: Arc::clone(&self.active_flag),
            inner: Arc::clone(&self.storage),
        })
    }
}

struct ScopedExtensionHost<'a> {
    ext_id: &'a str,
    permissions: &'a HashSet<Permission>,
    active_flag: &'a Arc<AtomicBool>,
    clipboard: &'a Arc<dyn HostClipboard>,
    clipboard_monitor: Option<&'a Arc<dyn HostClipboardMonitor>>,
    file_reader: &'a Arc<dyn HostFileReader>,
    thumbnail_provider: &'a Arc<dyn HostThumbnailProvider>,
    screen_capture: Option<&'a Arc<dyn HostScreenCapture>>,
    ocr: Option<&'a Arc<dyn HostOcr>>,
    shell_launcher: Option<&'a Arc<dyn HostShellLauncher>>,
    notifier: &'a Arc<dyn HostNotifier>,
    registries: &'a mut ContributionRegistries,
    hotkeys: &'a mut HotkeyManager,
    hotkey_overrides: &'a BTreeMap<String, HotkeySpec>,
    storage: Arc<PermissionCheckedStorage>,
    events: &'a EventBus,
    staged: &'a mut OwnedContributions,
    staged_subs: &'a Mutex<Vec<SharedClipboardSub>>,
}

impl ScopedExtensionHost<'_> {
    fn insert_owned<T>(
        map: &mut BTreeMap<String, (String, T)>,
        ext_id: &str,
        id: &str,
        value: T,
        kind: &str,
        tracked: &mut Vec<String>,
    ) -> Result<()> {
        validate_namespaced_id(id)?;
        if map.contains_key(id) {
            return Err(NianovaError::AlreadyRegistered(format!("{kind} {id}")));
        }
        map.insert(id.to_string(), (ext_id.to_string(), value));
        tracked.push(id.to_string());
        Ok(())
    }
}

impl ExtensionHost for ScopedExtensionHost<'_> {
    fn extension_id(&self) -> &str {
        self.ext_id
    }

    fn register_command(&mut self, contribution: CommandContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_owned(
            &mut self.registries.commands,
            self.ext_id,
            &id,
            contribution,
            "command",
            &mut self.staged.command_ids,
        )
    }

    fn register_hotkey(&mut self, contribution: HotkeyContribution) -> Result<()> {
        if !self.permissions.contains(&Permission::GlobalHotkey) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} lacks Permission::GlobalHotkey",
                self.ext_id
            )));
        }
        validate_namespaced_id(&contribution.id)?;
        let label = if contribution.description.trim().is_empty() {
            contribution.command_id.clone()
        } else {
            contribution.description.clone()
        };

        if let Some(override_spec) = self.hotkey_overrides.get(&contribution.id) {
            let override_binding = HotkeyBinding {
                id: contribution.id.clone(),
                extension_id: self.ext_id.to_string(),
                command_id: contribution.command_id.clone(),
                label: label.clone(),
                current: override_spec.clone(),
                default: contribution.default_hotkey.clone(),
                os_id: None,
            };
            match self.hotkeys.register_binding(override_binding) {
                Ok(()) => return Ok(()),
                Err(NianovaError::Conflict(msg)) => {
                    tracing::warn!(
                        hotkey_id = %contribution.id,
                        override_key = %override_spec.display(),
                        reason = %msg,
                        "hotkey override conflicts; falling back to default"
                    );
                }
                Err(err) => return Err(err),
            }
        }

        self.hotkeys.register_binding(HotkeyBinding {
            id: contribution.id,
            extension_id: self.ext_id.to_string(),
            command_id: contribution.command_id,
            label,
            current: contribution.default_hotkey.clone(),
            default: contribution.default_hotkey,
            os_id: None,
        })
    }

    fn register_search_provider(&mut self, provider: Arc<dyn SearchProvider>) -> Result<()> {
        let id = provider.id().to_string();
        Self::insert_owned(
            &mut self.registries.search_providers,
            self.ext_id,
            &id,
            provider,
            "search provider",
            &mut self.staged.search_provider_ids,
        )
    }

    fn register_context_action(&mut self, contribution: ContextActionContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_owned(
            &mut self.registries.context_actions,
            self.ext_id,
            &id,
            contribution,
            "context action",
            &mut self.staged.context_action_ids,
        )
    }

    fn register_preview_provider(&mut self, provider: Arc<dyn PreviewProvider>) -> Result<()> {
        let id = provider.id().to_string();
        Self::insert_owned(
            &mut self.registries.preview_providers,
            self.ext_id,
            &id,
            provider,
            "preview provider",
            &mut self.staged.preview_provider_ids,
        )
    }

    fn register_tray_entry(&mut self, contribution: TrayEntryContribution) -> Result<()> {
        let id = contribution.id.clone();
        Self::insert_owned(
            &mut self.registries.tray_entries,
            self.ext_id,
            &id,
            contribution,
            "tray entry",
            &mut self.staged.tray_entry_ids,
        )
    }

    fn register_settings_schema(&mut self, fields: Vec<SettingField>) -> Result<()> {
        if self.registries.settings_schemas.contains_key(self.ext_id) {
            return Err(NianovaError::AlreadyRegistered(format!(
                "settings schema {}",
                self.ext_id
            )));
        }
        self.registries
            .settings_schemas
            .insert(self.ext_id.to_string(), fields);
        self.staged.settings_schema_ext_id = Some(self.ext_id.to_string());
        Ok(())
    }

    fn claim_capability(&mut self, capability: HostCapability) -> Result<()> {
        if let Some(owner) = self.registries.capabilities.get(&capability) {
            return Err(NianovaError::Conflict(format!(
                "capability {capability:?} already claimed by {owner}"
            )));
        }
        self.registries
            .capabilities
            .insert(capability, self.ext_id.to_owned());
        self.staged.capabilities.push(capability);
        Ok(())
    }

    fn storage(&self) -> &dyn ExtensionStorage {
        self.storage.as_ref()
    }

    fn storage_handle(&self) -> Result<Arc<dyn ExtensionStorage>> {
        self.storage.ensure_active()?;
        Ok(self.storage.clone())
    }

    fn clipboard(&self) -> Result<Arc<dyn HostClipboard>> {
        checked_clipboard_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.clipboard,
        )
    }

    fn clipboard_reader(&self) -> Result<Arc<dyn HostClipboard>> {
        checked_clipboard_reader_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.clipboard,
        )
    }

    fn subscribe_clipboard(
        &self,
        handler: Arc<dyn Fn(u32) + Send + Sync>,
    ) -> Result<ClipboardSubscription> {
        if !self.permissions.contains(&Permission::ClipboardRead) {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {} lacks Permission::ClipboardRead",
                self.ext_id
            )));
        }
        let Some(monitor) = self.clipboard_monitor else {
            return Err(NianovaError::PermissionDenied(
                "clipboard monitor unavailable".into(),
            ));
        };
        let active = Arc::clone(self.active_flag);
        let gated = Arc::new(move |seq: u32| {
            if active.load(Ordering::Acquire) {
                handler(seq);
            }
        });
        let sub = monitor.subscribe(gated)?;
        let shared = Arc::new(Mutex::new(Some(sub)));
        self.staged_subs.lock().push(Arc::clone(&shared));
        Ok(ClipboardSubscription::new(move || {
            let _ = shared.lock().take();
        }))
    }

    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>> {
        checked_file_reader_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.file_reader,
        )
    }

    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>> {
        checked_thumbnail_provider_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.thumbnail_provider,
        )
    }

    fn screen_capture(&self) -> Result<Arc<dyn HostScreenCapture>> {
        checked_screen_capture_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.screen_capture,
        )
    }

    fn ocr(&self) -> Result<Arc<dyn HostOcr>> {
        checked_ocr_for(self.ext_id, self.permissions, self.active_flag, self.ocr)
    }

    fn shell_launcher(&self) -> Result<Arc<dyn HostShellLauncher>> {
        checked_shell_launcher_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.shell_launcher,
        )
    }

    fn file_exporter(&self) -> Result<Arc<dyn HostFileExporter>> {
        checked_file_exporter_for(self.ext_id, self.permissions, self.active_flag)
    }

    fn notifier(&self) -> Arc<dyn HostNotifier> {
        Arc::new(ScopedNotifier {
            active: Arc::clone(self.active_flag),
            inner: Arc::clone(self.notifier),
        })
    }

    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(&self.registries.commands, self.events, command_id, payload)
    }
}

struct ReadOnlyExtensionHost<'a> {
    ext_id: &'a str,
    permissions: &'a HashSet<Permission>,
    active_flag: &'a Arc<AtomicBool>,
    clipboard: Option<&'a Arc<dyn HostClipboard>>,
    file_reader: Option<&'a Arc<dyn HostFileReader>>,
    thumbnail_provider: Option<&'a Arc<dyn HostThumbnailProvider>>,
    screen_capture: Option<&'a Arc<dyn HostScreenCapture>>,
    ocr: Option<&'a Arc<dyn HostOcr>>,
    shell_launcher: Option<&'a Arc<dyn HostShellLauncher>>,
    notifier: &'a Arc<dyn HostNotifier>,
    commands: &'a BTreeMap<String, (String, CommandContribution)>,
    storage: Arc<PermissionCheckedStorage>,
    events: &'a EventBus,
    phase: &'static str,
}

impl ExtensionHost for ReadOnlyExtensionHost<'_> {
    fn extension_id(&self) -> &str {
        self.ext_id
    }

    fn register_command(&mut self, _contribution: CommandContribution) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_hotkey(&mut self, _contribution: HotkeyContribution) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_search_provider(&mut self, _provider: Arc<dyn SearchProvider>) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_context_action(&mut self, _contribution: ContextActionContribution) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_preview_provider(&mut self, _provider: Arc<dyn PreviewProvider>) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_tray_entry(&mut self, _contribution: TrayEntryContribution) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn register_settings_schema(&mut self, _fields: Vec<SettingField>) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot register contributions during {}",
            self.phase
        )))
    }

    fn claim_capability(&mut self, _capability: HostCapability) -> Result<()> {
        Err(NianovaError::InvalidInput(format!(
            "cannot claim capabilities during {}",
            self.phase
        )))
    }

    fn storage(&self) -> &dyn ExtensionStorage {
        self.storage.as_ref()
    }

    fn storage_handle(&self) -> Result<Arc<dyn ExtensionStorage>> {
        self.storage.ensure_active()?;
        Ok(self.storage.clone())
    }

    fn clipboard(&self) -> Result<Arc<dyn HostClipboard>> {
        let Some(inner) = self.clipboard else {
            return Err(NianovaError::PermissionDenied(format!(
                "clipboard service unavailable during {}",
                self.phase
            )));
        };
        checked_clipboard_for(self.ext_id, self.permissions, self.active_flag, inner)
    }

    fn clipboard_reader(&self) -> Result<Arc<dyn HostClipboard>> {
        let Some(inner) = self.clipboard else {
            return Err(NianovaError::PermissionDenied(format!(
                "clipboard reader unavailable during {}",
                self.phase
            )));
        };
        checked_clipboard_reader_for(self.ext_id, self.permissions, self.active_flag, inner)
    }

    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>> {
        let Some(inner) = self.file_reader else {
            return Err(NianovaError::PermissionDenied(format!(
                "file reader unavailable during {}",
                self.phase
            )));
        };
        checked_file_reader_for(self.ext_id, self.permissions, self.active_flag, inner)
    }

    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>> {
        let Some(inner) = self.thumbnail_provider else {
            return Err(NianovaError::PermissionDenied(format!(
                "thumbnail provider unavailable during {}",
                self.phase
            )));
        };
        checked_thumbnail_provider_for(self.ext_id, self.permissions, self.active_flag, inner)
    }

    fn screen_capture(&self) -> Result<Arc<dyn HostScreenCapture>> {
        checked_screen_capture_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.screen_capture,
        )
    }

    fn ocr(&self) -> Result<Arc<dyn HostOcr>> {
        checked_ocr_for(self.ext_id, self.permissions, self.active_flag, self.ocr)
    }

    fn shell_launcher(&self) -> Result<Arc<dyn HostShellLauncher>> {
        checked_shell_launcher_for(
            self.ext_id,
            self.permissions,
            self.active_flag,
            self.shell_launcher,
        )
    }

    fn file_exporter(&self) -> Result<Arc<dyn HostFileExporter>> {
        checked_file_exporter_for(self.ext_id, self.permissions, self.active_flag)
    }

    fn notifier(&self) -> Arc<dyn HostNotifier> {
        Arc::new(ScopedNotifier {
            active: Arc::clone(self.active_flag),
            inner: Arc::clone(self.notifier),
        })
    }

    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(self.commands, self.events, command_id, payload)
    }
}

fn dispatch_command(
    commands: &BTreeMap<String, (String, CommandContribution)>,
    events: &EventBus,
    command_id: &str,
    payload: Option<&str>,
) -> Result<()> {
    let (_, command) = commands
        .get(command_id)
        .ok_or_else(|| NianovaError::NotFound(format!("command not found: {command_id}")))?;
    run_command(command.handler.as_ref(), events, command_id, payload)
}

fn run_command(
    handler: &dyn nianova_ext_sdk::CommandHandler,
    events: &EventBus,
    command_id: &str,
    payload: Option<&str>,
) -> Result<()> {
    handler.execute(payload)?;
    events.publish(&CoreEvent::CommandExecuted {
        command_id: command_id.to_string(),
    });
    Ok(())
}

/// Single owner of extensions, sandboxed storage, hotkeys, capabilities, events, and all contribution registries.
pub struct ExtensionManager {
    storage: Arc<dyn AppStorage>,
    events: EventBus,
    clipboard: Arc<dyn HostClipboard>,
    clipboard_monitor: Option<Arc<dyn HostClipboardMonitor>>,
    file_reader: Arc<dyn HostFileReader>,
    thumbnail_provider: Arc<dyn HostThumbnailProvider>,
    screen_capture: Option<Arc<dyn HostScreenCapture>>,
    ocr: Option<Arc<dyn HostOcr>>,
    shell_launcher: Option<Arc<dyn HostShellLauncher>>,
    notifier: Arc<dyn HostNotifier>,
    hotkeys: HotkeyManager,
    hotkey_overrides: BTreeMap<String, HotkeySpec>,
    context_menu_policy: ContextMenuPolicy,
    preview_routes: BTreeMap<String, String>,
    registries: ContributionRegistries,
    extensions: BTreeMap<String, ExtensionRecord>,
    order: Vec<String>,
}

impl ExtensionManager {
    /// Creates a new manager backed by `storage` and publishing lifecycle events to `events`.
    pub fn new(storage: Arc<dyn AppStorage>, events: EventBus) -> Self {
        Self::with_services(
            storage,
            events.clone(),
            Arc::new(UnavailableClipboard),
            Arc::new(EventBusNotifier(events)),
        )
    }

    /// Creates a new manager with a controlled [`HostClipboard`] service and default event-bus notifier.
    pub fn with_clipboard(
        storage: Arc<dyn AppStorage>,
        events: EventBus,
        clipboard: Arc<dyn HostClipboard>,
    ) -> Self {
        Self::with_services(
            storage,
            events.clone(),
            clipboard,
            Arc::new(EventBusNotifier(events)),
        )
    }

    /// Creates a new manager with controlled clipboard and user-feedback services.
    pub fn with_services(
        storage: Arc<dyn AppStorage>,
        events: EventBus,
        clipboard: Arc<dyn HostClipboard>,
        notifier: Arc<dyn HostNotifier>,
    ) -> Self {
        Self::with_full_services(
            storage,
            events,
            clipboard,
            notifier,
            Arc::new(UnavailableThumbnailProvider),
        )
    }

    /// Creates a new manager with controlled clipboard, feedback, and thumbnail services.
    pub fn with_full_services(
        storage: Arc<dyn AppStorage>,
        events: EventBus,
        clipboard: Arc<dyn HostClipboard>,
        notifier: Arc<dyn HostNotifier>,
        thumbnail_provider: Arc<dyn HostThumbnailProvider>,
    ) -> Self {
        Self {
            storage,
            events,
            clipboard,
            clipboard_monitor: None,
            file_reader: Arc::new(LocalHostFileReader),
            thumbnail_provider,
            screen_capture: None,
            ocr: None,
            shell_launcher: None,
            notifier,
            hotkeys: HotkeyManager::new(),
            hotkey_overrides: BTreeMap::new(),
            context_menu_policy: ContextMenuPolicy::default(),
            preview_routes: BTreeMap::new(),
            registries: ContributionRegistries::default(),
            extensions: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    /// Configures the desktop capture service used by ScreenCapture extensions.
    pub fn set_screen_capture_backend(&mut self, backend: Arc<dyn HostScreenCapture>) {
        self.screen_capture = Some(backend);
    }

    /// Configures the OCR service used by `Permission::Ocr` extensions.
    pub fn set_ocr_backend(&mut self, backend: Arc<dyn HostOcr>) {
        self.ocr = Some(backend);
    }

    /// Configures the controlled shell launcher exposed to `Permission::FileOps` extensions.
    pub fn set_shell_launcher(&mut self, launcher: Arc<dyn HostShellLauncher>) {
        self.shell_launcher = Some(launcher);
    }

    /// Builder variant of [`Self::set_shell_launcher`].
    pub fn with_shell_launcher(mut self, launcher: Arc<dyn HostShellLauncher>) -> Self {
        self.set_shell_launcher(launcher);
        self
    }

    /// Configures the clipboard change monitor used by `ExtensionHost::subscribe_clipboard`.
    pub fn set_clipboard_monitor(&mut self, monitor: Arc<dyn HostClipboardMonitor>) {
        self.clipboard_monitor = Some(monitor);
    }

    /// Replaces the controlled [`HostClipboard`] backend exposed to extensions.
    pub fn set_clipboard_backend(&mut self, clipboard: Arc<dyn HostClipboard>) {
        self.clipboard = clipboard;
    }

    /// Validates and registers an extension without activating it yet.
    pub fn register(&mut self, ext: Box<dyn NianovaExtension>) -> Result<()> {
        let manifest = ext.manifest();
        manifest.validate()?;
        let id = manifest.id.clone();
        let permissions: HashSet<Permission> = manifest.permissions.iter().copied().collect();
        if self.extensions.contains_key(&id) {
            return Err(NianovaError::AlreadyRegistered(format!("extension {id}")));
        }
        let storage: Arc<dyn ExtensionStorage> = Arc::from(self.storage.for_extension(&id)?);
        self.extensions.insert(
            id.clone(),
            ExtensionRecord {
                ext: Arc::from(ext),
                permissions,
                storage,
                active_flag: Arc::new(AtomicBool::new(false)),
                enabled: false,
                active: false,
                last_error: None,
                owned: OwnedContributions::default(),
            },
        );
        self.order.push(id);
        Ok(())
    }

    /// Reconciles active extensions against `disabled` and `overrides`.
    ///
    /// Core extensions are always activated first regardless of `disabled`.
    pub fn activate_all(
        &mut self,
        disabled: &BTreeSet<String>,
        overrides: &BTreeMap<String, HotkeySpec>,
    ) {
        self.activate_with_preferences(&BTreeSet::new(), disabled, overrides);
    }

    /// Explicit opt-ins allow default-off extensions to stay enabled across restarts.
    pub fn activate_with_preferences(
        &mut self,
        enabled: &BTreeSet<String>,
        disabled: &BTreeSet<String>,
        overrides: &BTreeMap<String, HotkeySpec>,
    ) {
        self.hotkey_overrides = overrides.clone();

        let mut core_ids = Vec::new();
        let mut other_ids = Vec::new();
        for id in &self.order {
            let is_core = self
                .extensions
                .get(id)
                .is_some_and(|rec| rec.ext.manifest().kind == ExtensionKind::Core);
            if is_core {
                core_ids.push(id.clone());
            } else {
                other_ids.push(id.clone());
            }
        }

        for id in core_ids.into_iter().chain(other_ids) {
            let (is_core, default_enabled, was_active) = {
                let rec = self.extensions.get(&id).expect("extension registered");
                let m = rec.ext.manifest();
                (m.kind == ExtensionKind::Core, m.default_enabled, rec.active)
            };
            let should_enable =
                is_core || ((default_enabled || enabled.contains(&id)) && !disabled.contains(&id));

            if should_enable {
                if !was_active {
                    let _ = self.activate_record(&id);
                }
            } else if was_active {
                self.deactivate_record(&id);
            } else if let Some(rec) = self.extensions.get_mut(&id) {
                rec.enabled = false;
            }
        }

        self.events.publish(&CoreEvent::ExtensionsChanged);
    }

    /// Enables or disables a registered extension transactionally.
    pub fn set_enabled(&mut self, ext_id: &str, enabled: bool) -> Result<()> {
        let (can_disable, is_core, was_enabled, was_active) = {
            let rec = self
                .extensions
                .get(ext_id)
                .ok_or_else(|| NianovaError::NotFound(format!("extension not found: {ext_id}")))?;
            let m = rec.ext.manifest();
            (
                m.can_disable,
                m.kind == ExtensionKind::Core,
                rec.enabled,
                rec.active,
            )
        };

        if !enabled {
            if is_core || !can_disable {
                return Err(NianovaError::PermissionDenied(format!(
                    "extension {ext_id} cannot be disabled"
                )));
            }
            if !was_enabled && !was_active {
                return Ok(());
            }
            self.deactivate_record(ext_id);
            self.events.publish(&CoreEvent::ExtensionsChanged);
            return Ok(());
        }

        if was_enabled && was_active {
            return Ok(());
        }

        let result = self.activate_record(ext_id);
        self.events.publish(&CoreEvent::ExtensionsChanged);
        result
    }

    fn activate_record(&mut self, ext_id: &str) -> Result<()> {
        let mut staged = OwnedContributions::default();
        let staged_subs = Mutex::new(Vec::new());
        // Mint a fresh active flag on each activation so handles retained across
        // deactivate/re-enable stay permanently revoked.
        let fresh_flag = Arc::new(AtomicBool::new(true));
        let result = {
            let rec = self
                .extensions
                .get_mut(ext_id)
                .expect("extension registered");
            rec.active_flag = Arc::clone(&fresh_flag);
            let mut host = ScopedExtensionHost {
                ext_id,
                permissions: &rec.permissions,
                active_flag: &rec.active_flag,
                clipboard: &self.clipboard,
                clipboard_monitor: self.clipboard_monitor.as_ref(),
                file_reader: &self.file_reader,
                thumbnail_provider: &self.thumbnail_provider,
                screen_capture: self.screen_capture.as_ref(),
                ocr: self.ocr.as_ref(),
                shell_launcher: self.shell_launcher.as_ref(),
                notifier: &self.notifier,
                registries: &mut self.registries,
                hotkeys: &mut self.hotkeys,
                hotkey_overrides: &self.hotkey_overrides,
                storage: rec.scoped_storage(),
                events: &self.events,
                staged: &mut staged,
                staged_subs: &staged_subs,
            };
            rec.ext.activate(&mut host)
        };
        staged.clipboard_subs = staged_subs.into_inner();

        match result {
            Ok(()) => {
                let rec = self
                    .extensions
                    .get_mut(ext_id)
                    .expect("extension registered");
                rec.enabled = true;
                rec.active = true;
                rec.last_error = None;
                rec.owned = staged;
                Ok(())
            }
            Err(err) => {
                fresh_flag.store(false, Ordering::Release);
                staged.cancel_subscriptions();
                self.registries.remove_owned(&staged);
                self.hotkeys.remove_by_extension_deferred(ext_id);
                tracing::warn!(ext_id, error = %err, "extension activation failed; rolled back");
                let rec = self
                    .extensions
                    .get_mut(ext_id)
                    .expect("extension registered");
                rec.enabled = true;
                rec.active = false;
                rec.last_error = Some(err.to_string());
                rec.owned = OwnedContributions::default();
                Err(err)
            }
        }
    }

    fn deactivate_record(&mut self, ext_id: &str) {
        let mut owned = {
            let rec = self
                .extensions
                .get_mut(ext_id)
                .expect("extension registered");
            rec.active_flag.store(false, Ordering::Release);
            let mut host = ReadOnlyExtensionHost {
                ext_id,
                permissions: &rec.permissions,
                active_flag: &rec.active_flag,
                clipboard: None,
                file_reader: None,
                thumbnail_provider: None,
                screen_capture: None,
                ocr: None,
                shell_launcher: None,
                notifier: &self.notifier,
                commands: &self.registries.commands,
                storage: rec.scoped_storage(),
                events: &self.events,
                phase: "deactivation",
            };
            rec.ext.deactivate(&mut host);
            rec.enabled = false;
            rec.active = false;
            std::mem::take(&mut rec.owned)
        };

        owned.cancel_subscriptions();
        self.registries.remove_owned(&owned);
        self.hotkeys.remove_by_extension_deferred(ext_id);
    }

    /// Notifies an active extension that one of its persisted settings changed.
    pub fn notify_settings_changed(&mut self, ext_id: &str) {
        if let Some(rec) = self.extensions.get(ext_id)
            && rec.active
        {
            let host = ReadOnlyExtensionHost {
                ext_id,
                permissions: &rec.permissions,
                active_flag: &rec.active_flag,
                clipboard: Some(&self.clipboard),
                file_reader: Some(&self.file_reader),
                thumbnail_provider: Some(&self.thumbnail_provider),
                screen_capture: self.screen_capture.as_ref(),
                ocr: self.ocr.as_ref(),
                shell_launcher: self.shell_launcher.as_ref(),
                notifier: &self.notifier,
                commands: &self.registries.commands,
                storage: rec.scoped_storage(),
                events: &self.events,
                phase: "settings refresh",
            };
            rec.ext.on_settings_changed(&host);
        }
        self.events.publish(&CoreEvent::SettingsChanged);
    }

    fn extension_display_name(&self, ext_id: &str) -> String {
        self.extensions
            .get(ext_id)
            .map(|rec| rec.ext.manifest().display_name.clone())
            .unwrap_or_else(|| ext_id.to_owned())
    }

    /// Returns whether `ext_id` is currently active.
    pub fn is_active(&self, ext_id: &str) -> bool {
        self.extensions.get(ext_id).is_some_and(|rec| rec.active)
    }

    /// Returns whether `ext_id` is currently enabled.
    pub fn is_enabled(&self, ext_id: &str) -> bool {
        self.extensions.get(ext_id).is_some_and(|rec| rec.enabled)
    }

    /// Returns whether an active extension currently claims `capability`.
    pub fn has_capability(&self, capability: HostCapability) -> bool {
        self.registries.capabilities.contains_key(&capability)
    }

    /// Returns the host-owned context-menu presentation policy.
    pub fn context_menu_policy(&self) -> &ContextMenuPolicy {
        &self.context_menu_policy
    }

    /// Replaces the host-owned context-menu presentation policy.
    pub fn set_context_menu_policy(&mut self, policy: ContextMenuPolicy) {
        self.context_menu_policy = policy;
    }

    /// Returns user-configured preview provider routes keyed by lowercase extension without dot.
    pub fn preview_routes(&self) -> &BTreeMap<String, String> {
        &self.preview_routes
    }

    /// Replaces user-configured preview routes, normalizing extensions to lowercase without leading dot.
    pub fn set_preview_routes(&mut self, routes: BTreeMap<String, String>) {
        self.preview_routes = routes
            .into_iter()
            .filter_map(|(ext, provider_id)| {
                let norm_ext = normalize_ext(&ext);
                let trimmed_id = provider_id.trim();
                (!norm_ext.is_empty() && !trimmed_id.is_empty())
                    .then(|| (norm_ext, trimmed_id.to_owned()))
            })
            .collect();
    }

    /// Sets or clears the preferred preview provider/view ID for a file extension.
    pub fn set_preview_route(&mut self, ext: &str, provider_id: Option<String>) {
        let norm_ext = normalize_ext(ext);
        if norm_ext.is_empty() {
            return;
        }
        match provider_id.as_deref().map(str::trim) {
            Some(id) if !id.is_empty() => {
                self.preview_routes.insert(norm_ext, id.to_owned());
            }
            _ => {
                self.preview_routes.remove(&norm_ext);
            }
        }
    }

    /// A UI factory may render without Storage permission. In that case the
    /// handle is present but every operation returns PermissionDenied.
    pub fn ui_storage_for(&self, ext_id: &str) -> Option<Arc<dyn ExtensionStorage>> {
        let rec = self.extensions.get(ext_id)?;
        if !rec.active {
            return None;
        }
        Some(rec.scoped_storage())
    }

    /// Returns a permission-checked write-only clipboard handle for an active extension, if permitted.
    pub fn clipboard_for(&self, ext_id: &str) -> Option<Arc<dyn HostClipboard>> {
        let rec = self.extensions.get(ext_id)?;
        if !rec.active {
            return None;
        }
        checked_clipboard_for(ext_id, &rec.permissions, &rec.active_flag, &self.clipboard).ok()
    }

    /// Returns a permission-checked read-only clipboard handle for an active extension, if permitted.
    pub fn clipboard_reader_for(&self, ext_id: &str) -> Option<Arc<dyn HostClipboard>> {
        let rec = self.extensions.get(ext_id)?;
        if !rec.active {
            return None;
        }
        checked_clipboard_reader_for(ext_id, &rec.permissions, &rec.active_flag, &self.clipboard)
            .ok()
    }

    /// Returns a permission-checked thumbnail handle for an active extension, if permitted.
    pub fn thumbnail_provider_for(&self, ext_id: &str) -> Option<Arc<dyn HostThumbnailProvider>> {
        let rec = self.extensions.get(ext_id)?;
        if !rec.active {
            return None;
        }
        checked_thumbnail_provider_for(
            ext_id,
            &rec.permissions,
            &rec.active_flag,
            &self.thumbnail_provider,
        )
        .ok()
    }

    /// Returns a generation-scoped notifier handle for an active extension.
    pub fn notifier_for(&self, ext_id: &str) -> Option<Arc<dyn HostNotifier>> {
        let rec = self.extensions.get(ext_id)?;
        if !rec.active {
            return None;
        }
        Some(Arc::new(ScopedNotifier {
            active: Arc::clone(&rec.active_flag),
            inner: Arc::clone(&self.notifier),
        }))
    }

    /// Returns runtime statuses in deterministic registration order.
    pub fn list_statuses(&self) -> Vec<ExtensionStatus> {
        self.order
            .iter()
            .filter_map(|id| self.extensions.get(id))
            .map(|rec| ExtensionStatus {
                manifest: rec.ext.manifest().clone(),
                enabled: rec.enabled,
                active: rec.active,
                last_error: rec.last_error.clone(),
            })
            .collect()
    }

    /// Returns a read-only summary of contributions and capabilities owned by `ext_id`.
    pub fn describe_contributions(&self, ext_id: &str) -> Option<PluginContributionSummary> {
        if !self.extensions.contains_key(ext_id) {
            return None;
        }
        let commands = self
            .registries
            .commands
            .values()
            .filter(|(owner, _)| owner == ext_id)
            .map(|(_, cmd)| (cmd.id.clone(), cmd.title.clone()))
            .collect();
        let search_providers = self
            .registries
            .search_providers
            .values()
            .filter(|(owner, _)| owner == ext_id)
            .map(|(_, sp)| (sp.id().to_owned(), sp.priority()))
            .collect();
        let context_actions = self
            .registries
            .context_actions
            .values()
            .filter(|(owner, _)| owner == ext_id)
            .map(|(_, act)| (act.id.clone(), act.label.clone(), act.group))
            .collect();
        let preview_providers = self
            .registries
            .preview_providers
            .values()
            .filter(|(owner, _)| owner == ext_id)
            .map(|(_, pp)| (pp.id().to_owned(), pp.priority(), pp.supported_extensions()))
            .collect();
        let capabilities = self
            .registries
            .capabilities
            .iter()
            .filter_map(|(cap, owner)| (owner == ext_id).then_some(*cap))
            .collect();

        Some(PluginContributionSummary {
            commands,
            search_providers,
            context_actions,
            preview_providers,
            capabilities,
        })
    }

    /// Executes a registered command and publishes [`CoreEvent::CommandExecuted`].
    pub fn execute_command(&self, command_id: &str, payload: Option<&str>) -> Result<()> {
        dispatch_command(&self.registries.commands, &self.events, command_id, payload)
    }

    /// Validates a window factory's command ownership and snapshots its current activation.
    pub fn prepare_window_command(
        &self,
        command_id: &str,
        extension_id: &str,
    ) -> Result<impl FnOnce() -> Result<()> + use<>> {
        let (owner, _) =
            self.registries.commands.get(command_id).ok_or_else(|| {
                NianovaError::NotFound(format!("command not found: {command_id}"))
            })?;
        if owner != extension_id {
            return Err(NianovaError::PermissionDenied(format!(
                "extension {extension_id} does not own command {command_id}"
            )));
        }
        let record = self
            .extensions
            .get(owner)
            .filter(|record| record.active)
            .ok_or_else(|| {
                NianovaError::PermissionDenied(format!("inactive command: {command_id}"))
            })?;
        let active = Arc::clone(&record.active_flag);
        let id = command_id.to_owned();
        Ok(move || {
            if active.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(NianovaError::PermissionDenied(format!(
                    "inactive command: {id}"
                )))
            }
        })
    }

    /// Capture the current activation so queued work needs no manager lock and
    /// cannot run against a different activation after disable / re-enable.
    pub fn prepare_command(
        &self,
        command_id: &str,
    ) -> Result<impl FnOnce(Option<&str>) -> Result<()> + Send + 'static + use<>> {
        let (owner, command) =
            self.registries.commands.get(command_id).ok_or_else(|| {
                NianovaError::NotFound(format!("command not found: {command_id}"))
            })?;
        let record = self
            .extensions
            .get(owner)
            .ok_or_else(|| NianovaError::NotFound(format!("extension not found: {owner}")))?;
        let active = record.active_flag.clone();
        let handler = command.handler.clone();
        let events = self.events.clone();
        let id = command.id.clone();
        Ok(move |payload: Option<&str>| {
            if !active.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(format!(
                    "inactive command: {id}"
                )));
            }
            run_command(handler.as_ref(), &events, &id, payload)
        })
    }

    /// Returns registered search providers sorted by priority descending.
    pub fn search_providers(&self) -> Vec<Arc<dyn SearchProvider>> {
        let mut providers: Vec<Arc<dyn SearchProvider>> = self
            .registries
            .search_providers
            .values()
            .map(|(_, provider)| Arc::clone(provider))
            .collect();
        providers.sort_by(|a, b| {
            b.priority()
                .cmp(&a.priority())
                .then_with(|| a.id().cmp(b.id()))
        });
        providers
    }

    /// Returns `(core_actions, pinned_advanced, grouped_plugin_advanced)` matching `entry`.
    ///
    /// Both Advanced lists are empty unless an active extension holds [`HostCapability::AdvancedContextMenu`].
    pub fn resolved_context_actions_for(
        &self,
        entry: &FileEntry,
    ) -> (
        Vec<ContextActionContribution>,
        Vec<ResolvedContextAction>,
        Vec<ResolvedContextAction>,
    ) {
        let advanced_enabled = self.has_capability(HostCapability::AdvancedContextMenu);
        let mut pinned_order = HashMap::new();
        for (idx, id) in self
            .context_menu_policy
            .pinned_action_ids
            .iter()
            .enumerate()
        {
            pinned_order.entry(id.as_str()).or_insert(idx);
        }

        let mut core_actions = Vec::new();
        let mut pinned_advanced = Vec::new();
        let mut grouped_advanced = Vec::new();

        for (ext_id, action) in self.registries.context_actions.values() {
            if !action.predicate.matches(entry) {
                continue;
            }
            match action.group {
                ActionGroup::Core => core_actions.push(action.clone()),
                ActionGroup::Advanced if advanced_enabled => {
                    let is_pinned = pinned_order.contains_key(action.id.as_str());
                    let resolved = ResolvedContextAction {
                        action: action.clone(),
                        extension_id: ext_id.clone(),
                        extension_name: self.extension_display_name(ext_id),
                        pinned: is_pinned,
                    };
                    if is_pinned {
                        pinned_advanced.push(resolved);
                    } else {
                        grouped_advanced.push(resolved);
                    }
                }
                ActionGroup::Advanced => {}
            }
        }

        core_actions.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        pinned_advanced.sort_by(|a, b| {
            let ia = pinned_order
                .get(a.action.id.as_str())
                .copied()
                .unwrap_or(usize::MAX);
            let ib = pinned_order
                .get(b.action.id.as_str())
                .copied()
                .unwrap_or(usize::MAX);
            ia.cmp(&ib)
                .then_with(|| a.action.order.cmp(&b.action.order))
                .then_with(|| a.action.id.cmp(&b.action.id))
        });

        let sort_mode = self.context_menu_policy.sort_mode;
        grouped_advanced.sort_by(|a, b| {
            a.extension_name
                .cmp(&b.extension_name)
                .then_with(|| a.extension_id.cmp(&b.extension_id))
                .then_with(|| match sort_mode {
                    ContextActionSort::Order => a.action.order.cmp(&b.action.order),
                    ContextActionSort::Source => a
                        .action
                        .source_name
                        .cmp(&b.action.source_name)
                        .then_with(|| a.action.order.cmp(&b.action.order)),
                    ContextActionSort::Label => a.action.label.cmp(&b.action.label),
                })
                .then_with(|| a.action.id.cmp(&b.action.id))
        });

        (core_actions, pinned_advanced, grouped_advanced)
    }

    /// Returns `(core_actions, advanced_actions)` matching `entry`.
    ///
    /// Delegates to [`Self::resolved_context_actions_for`] with pinned actions listed first.
    pub fn context_actions_for(
        &self,
        entry: &FileEntry,
    ) -> (
        Vec<ContextActionContribution>,
        Vec<ContextActionContribution>,
    ) {
        let (core, pinned, grouped) = self.resolved_context_actions_for(entry);
        let advanced = pinned
            .into_iter()
            .chain(grouped)
            .map(|item| item.action)
            .collect();
        (core, advanced)
    }

    /// Returns all registered `ActionGroup::Advanced` actions regardless of predicate,
    /// sorted by `(extension_name, order, id)` with pin status applied.
    pub fn all_registered_advanced_actions(&self) -> Vec<ResolvedContextAction> {
        let pinned_set: HashSet<&str> = self
            .context_menu_policy
            .pinned_action_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut actions: Vec<ResolvedContextAction> = self
            .registries
            .context_actions
            .values()
            .filter(|(_, act)| act.group == ActionGroup::Advanced)
            .map(|(ext_id, act)| ResolvedContextAction {
                action: act.clone(),
                extension_id: ext_id.clone(),
                extension_name: self.extension_display_name(ext_id),
                pinned: pinned_set.contains(act.id.as_str()),
            })
            .collect();
        actions.sort_by(|a, b| {
            a.extension_name
                .cmp(&b.extension_name)
                .then_with(|| a.extension_id.cmp(&b.extension_id))
                .then_with(|| a.action.order.cmp(&b.action.order))
                .then_with(|| a.action.id.cmp(&b.action.id))
        });
        actions
    }

    /// Returns metadata for all registered static preview providers.
    pub fn preview_provider_infos(&self) -> Vec<PreviewProviderInfo> {
        let mut infos: Vec<PreviewProviderInfo> = self
            .registries
            .preview_providers
            .values()
            .map(|(ext_id, provider)| PreviewProviderInfo {
                id: provider.id().to_owned(),
                extension_id: ext_id.clone(),
                extension_name: self.extension_display_name(ext_id),
                priority: provider.priority(),
                supported_extensions: provider.supported_extensions(),
            })
            .collect();
        infos.sort_by(|a, b| {
            a.extension_name
                .cmp(&b.extension_name)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.id.cmp(&b.id))
        });
        infos
    }

    /// Returns metadata for all registered static preview providers matching `entry`.
    ///
    /// Empty unless an active extension holds [`HostCapability::PreviewPanel`].
    pub fn preview_candidates_for(&self, entry: &FileEntry) -> Vec<PreviewProviderInfo> {
        if !self.has_capability(HostCapability::PreviewPanel) {
            return Vec::new();
        }
        let mut infos: Vec<PreviewProviderInfo> = self
            .registries
            .preview_providers
            .values()
            .filter(|(_, provider)| provider.supports_specificity(entry).is_some())
            .map(|(ext_id, provider)| PreviewProviderInfo {
                id: provider.id().to_owned(),
                extension_id: ext_id.clone(),
                extension_name: self.extension_display_name(ext_id),
                priority: provider.priority(),
                supported_extensions: provider.supported_extensions(),
            })
            .collect();
        infos.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
        infos
    }

    /// Resolves the winning preview provider or custom view ID across static and custom candidates.
    ///
    /// Ranking order: user `preview_routes[ext]` > `specificity` > `priority` > `id` ascending.
    /// Returns `None` unless an active extension holds [`HostCapability::PreviewPanel`].
    pub fn resolve_preview_winner(
        &self,
        entry: &FileEntry,
        custom_candidates: &[PreviewProviderInfo],
    ) -> Option<String> {
        if !self.has_capability(HostCapability::PreviewPanel) {
            return None;
        }
        let ext = normalize_ext(&entry.extension);
        let preferred_id = (!ext.is_empty())
            .then(|| self.preview_routes.get(&ext).map(String::as_str))
            .flatten();

        let static_iter = self
            .registries
            .preview_providers
            .values()
            .filter_map(|(_, provider)| {
                provider
                    .supports_specificity(entry)
                    .map(|spec| (provider.id(), spec, provider.priority()))
            });
        let custom_iter = custom_candidates.iter().map(|cand| {
            (
                cand.id.as_str(),
                custom_specificity(cand, &ext),
                cand.priority,
            )
        });

        static_iter
            .chain(custom_iter)
            .max_by_key(|(id, spec, prio)| (preferred_id == Some(*id), *spec, *prio, Reverse(*id)))
            .map(|(id, _, _)| id.to_owned())
    }

    /// Returns the winning static preview provider for `entry`, or `None` if preview
    /// capability is not active or no provider supports `entry`.
    ///
    /// Ranking order: user `preview_routes[ext]` > `specificity` > `priority` > `id` ascending.
    /// Callers doing file I/O should clone the returned `Arc` and drop the manager lock before invoking `preview`.
    pub fn preview_provider_for(&self, entry: &FileEntry) -> Option<Arc<dyn PreviewProvider>> {
        if !self.has_capability(HostCapability::PreviewPanel) {
            return None;
        }
        let ext = normalize_ext(&entry.extension);
        let preferred_id = (!ext.is_empty())
            .then(|| self.preview_routes.get(&ext).map(String::as_str))
            .flatten();

        self.registries
            .preview_providers
            .values()
            .filter_map(|(_, provider)| {
                provider
                    .supports_specificity(entry)
                    .map(|spec| (provider, spec))
            })
            .max_by_key(|(provider, spec)| {
                (
                    preferred_id == Some(provider.id()),
                    *spec,
                    provider.priority(),
                    Reverse(provider.id()),
                )
            })
            .map(|(provider, _)| Arc::clone(provider))
    }

    /// Resolves preview content for `entry`, or `Ok(None)` if preview is disabled or unsupported.
    pub fn preview_for(&self, entry: &FileEntry) -> Result<Option<PreviewContent>> {
        let Some(provider) = self.preview_provider_for(entry) else {
            return Ok(None);
        };
        provider.preview(entry).map(Some)
    }

    /// Returns registered tray entries sorted by `order`.
    pub fn tray_entries(&self) -> Vec<TrayEntryContribution> {
        let mut entries: Vec<TrayEntryContribution> = self
            .registries
            .tray_entries
            .values()
            .map(|(_, entry)| entry.clone())
            .collect();
        entries.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        entries
    }

    /// Returns the declared `icon_key` for the extension owning `command_id`, if any.
    pub fn icon_key_for_command(&self, command_id: &str) -> Option<String> {
        let (owner, _) = self.registries.commands.get(command_id)?;
        self.extensions
            .get(owner)
            .and_then(|rec| rec.ext.manifest().icon_key.clone())
    }

    /// Returns active tray entries owned by `Core` or `OfficialFeature` extensions,
    /// sorted deterministically by `(order, id)`.
    pub fn official_tray_entries(&self) -> Vec<TrayEntryContribution> {
        let mut entries: Vec<TrayEntryContribution> = self
            .registries
            .tray_entries
            .values()
            .filter(|(ext_id, _)| {
                self.extensions.get(ext_id).is_some_and(|rec| {
                    rec.active
                        && matches!(
                            rec.ext.manifest().kind,
                            ExtensionKind::Core | ExtensionKind::OfficialFeature
                        )
                })
            })
            .map(|(_, entry)| entry.clone())
            .collect();
        entries.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        entries
    }

    /// Returns optional compile-time PNG icon bytes provided by `ext_id`, if registered.
    pub fn plugin_icon_png(&self, ext_id: &str) -> Option<Vec<u8>> {
        self.extensions
            .get(ext_id)
            .and_then(|rec| rec.ext.icon_png().map(|bytes| bytes.to_vec()))
    }

    /// Returns registered legacy declarative settings schemas paired with their extension ID.
    pub fn settings_schemas(&self) -> Vec<(String, Vec<SettingField>)> {
        self.registries
            .settings_schemas
            .iter()
            .map(|(ext_id, fields)| (ext_id.clone(), fields.clone()))
            .collect()
    }

    /// Returns unified hotkey slots merging active bindings and disabled plugins' declared slots.
    pub fn all_hotkey_slots(&self) -> Vec<HotkeySlotInfo> {
        let mut slots = Vec::new();
        let mut seen_ids = HashSet::new();

        for binding in self.hotkeys.list() {
            seen_ids.insert(binding.id.clone());
            let ext_enabled = self.is_enabled(&binding.extension_id);
            slots.push(HotkeySlotInfo {
                id: binding.id,
                extension_name: self.extension_display_name(&binding.extension_id),
                extension_id: binding.extension_id,
                extension_enabled: ext_enabled,
                command_id: binding.command_id,
                label: binding.label,
                current: binding.current,
                default: binding.default,
                conflict_with: None,
            });
        }

        for ext_id in &self.order {
            let Some(rec) = self.extensions.get(ext_id) else {
                continue;
            };
            let ext_name = rec.ext.manifest().display_name.clone();
            for contrib in rec.ext.declared_hotkeys() {
                if seen_ids.contains(&contrib.id) {
                    continue;
                }
                seen_ids.insert(contrib.id.clone());
                let label = if contrib.description.trim().is_empty() {
                    contrib.command_id.clone()
                } else {
                    contrib.description.clone()
                };
                let current = self
                    .hotkey_overrides
                    .get(&contrib.id)
                    .cloned()
                    .unwrap_or_else(|| contrib.default_hotkey.clone());
                slots.push(HotkeySlotInfo {
                    id: contrib.id,
                    extension_id: ext_id.clone(),
                    extension_name: ext_name.clone(),
                    extension_enabled: rec.enabled,
                    command_id: contrib.command_id,
                    label,
                    current,
                    default: contrib.default_hotkey,
                    conflict_with: None,
                });
            }
        }

        slots.sort_by(|a, b| {
            a.extension_name
                .cmp(&b.extension_name)
                .then_with(|| a.extension_id.cmp(&b.extension_id))
                .then_with(|| a.id.cmp(&b.id))
        });

        let canonical_keys: Vec<String> = slots
            .iter()
            .map(|slot| slot.current.canonical_key())
            .collect();
        let enabled_flags: Vec<bool> = slots.iter().map(|slot| slot.extension_enabled).collect();
        let conflict_labels: Vec<String> = slots
            .iter()
            .map(|slot| {
                if slot.label.trim().is_empty() {
                    slot.id.clone()
                } else {
                    slot.label.clone()
                }
            })
            .collect();

        for i in 0..slots.len() {
            let key_i = &canonical_keys[i];
            let conflict_idx = if enabled_flags[i] {
                // Active slots only conflict with other active slots; disabled plugins do not
                // occupy OS hotkeys and must not flag false conflicts on active plugins.
                (0..slots.len())
                    .find(|&j| j != i && enabled_flags[j] && &canonical_keys[j] == key_i)
            } else {
                // Disabled slots still report collisions with active slots so the user knows
                // re-enabling the plugin will collide.
                (0..slots.len())
                    .filter(|&j| j != i && &canonical_keys[j] == key_i)
                    .min_by_key(|&j| !enabled_flags[j])
            };
            if let Some(j) = conflict_idx {
                slots[i].conflict_with = Some(conflict_labels[j].clone());
            }
        }

        slots
    }

    /// Returns a read-only reference to the hotkey manager.
    pub fn hotkeys(&self) -> &HotkeyManager {
        &self.hotkeys
    }

    /// Returns a mutable reference to the hotkey manager.
    pub fn hotkeys_mut(&mut self) -> &mut HotkeyManager {
        &mut self.hotkeys
    }

    /// Clear a persisted override before the next reactivation.
    pub fn clear_hotkey_override(&mut self, binding_id: &str) {
        self.hotkey_overrides.remove(binding_id);
    }

    /// Records a hotkey override so rebound shortcuts persist across extension disable/re-enable.
    pub fn set_hotkey_override(&mut self, binding_id: &str, spec: HotkeySpec) {
        self.hotkey_overrides.insert(binding_id.to_string(), spec);
    }
}

impl Drop for ExtensionManager {
    fn drop(&mut self) {
        for record in self.extensions.values_mut() {
            record.active_flag.store(false, Ordering::Release);
            record.owned.cancel_subscriptions();
        }
    }
}
