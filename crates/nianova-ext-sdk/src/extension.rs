//! Core extension lifecycle and host registration traits.

use std::sync::Arc;

use crate::capture::{HostFileExporter, HostScreenCapture};
use crate::contributions::{
    ClipboardSubscription, CommandContribution, ContextActionContribution, HostCapability,
    HostClipboard, HostFileReader, HostNotifier, HostShellLauncher, HostThumbnailProvider,
    HotkeyContribution, PreviewProvider, SearchProvider, SettingField, TrayEntryContribution,
};
use crate::error::{NianovaError, Result};
use crate::manifest::ExtensionManifest;
use crate::ocr::HostOcr;
use crate::storage::ExtensionStorage;

/// Controlled host interface passed to extensions during activation and deactivation.
pub trait ExtensionHost {
    fn extension_id(&self) -> &str;
    fn register_command(&mut self, contribution: CommandContribution) -> Result<()>;
    fn register_hotkey(&mut self, contribution: HotkeyContribution) -> Result<()>;
    fn register_search_provider(&mut self, provider: Arc<dyn SearchProvider>) -> Result<()>;
    fn register_context_action(&mut self, contribution: ContextActionContribution) -> Result<()>;
    fn register_preview_provider(&mut self, provider: Arc<dyn PreviewProvider>) -> Result<()>;
    /// Registers a tray quick entry (internal/official-only; tray popover does not render third-party entries).
    fn register_tray_entry(&mut self, contribution: TrayEntryContribution) -> Result<()>;
    /// Registers legacy declarative settings metadata (plugins with custom UI use `SettingsPanelFactory`; host no longer builds forms).
    fn register_settings_schema(&mut self, fields: Vec<SettingField>) -> Result<()>;
    /// Claims exclusive ownership of a host capability domain while this extension is active.
    fn claim_capability(&mut self, capability: HostCapability) -> Result<()>;
    fn storage(&self) -> &dyn ExtensionStorage;
    /// Returns a permission-checked clipboard handle if the extension declares `ClipboardWrite`.
    fn clipboard(&self) -> Result<Arc<dyn HostClipboard>>;
    /// Returns a permission-checked read-only clipboard handle if the extension declares `ClipboardRead`.
    fn clipboard_reader(&self) -> Result<Arc<dyn HostClipboard>> {
        Err(NianovaError::PermissionDenied(
            "clipboard reader unavailable".into(),
        ))
    }
    /// Subscribes to OS clipboard change notifications if the extension declares `ClipboardRead`.
    fn subscribe_clipboard(
        &self,
        _handler: Arc<dyn Fn(u32) + Send + Sync>,
    ) -> Result<ClipboardSubscription> {
        Err(NianovaError::PermissionDenied(
            "clipboard monitor unavailable".into(),
        ))
    }
    /// Returns a generation-scoped storage handle if the extension declares `Storage`.
    fn storage_handle(&self) -> Result<Arc<dyn ExtensionStorage>> {
        Err(NianovaError::PermissionDenied(
            "storage handle unavailable".into(),
        ))
    }
    /// Returns a permission-checked read-only file handle if the extension declares `FileRead`.
    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>>;
    /// Returns a permission-checked thumbnail handle if the extension declares `FileRead`.
    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>>;
    /// Returns a generation-scoped capture service when ScreenCapture is granted.
    fn screen_capture(&self) -> Result<Arc<dyn HostScreenCapture>> {
        Err(NianovaError::PermissionDenied(
            "screen capture service unavailable".into(),
        ))
    }
    /// Returns a generation-scoped file exporter when FileOps is granted.
    fn file_exporter(&self) -> Result<Arc<dyn HostFileExporter>> {
        Err(NianovaError::PermissionDenied(
            "file export service unavailable".into(),
        ))
    }
    /// Returns a generation-scoped OCR service when `Permission::Ocr` is granted.
    fn ocr(&self) -> Result<Arc<dyn HostOcr>> {
        Err(NianovaError::PermissionDenied(
            "ocr service unavailable".into(),
        ))
    }
    /// Returns a generation-scoped shell launcher when `Permission::FileOps` is granted.
    fn shell_launcher(&self) -> Result<Arc<dyn HostShellLauncher>> {
        Err(NianovaError::PermissionDenied(
            "shell launcher service unavailable".into(),
        ))
    }
    /// Returns a feedback handle scoped to this extension's active generation.
    fn notifier(&self) -> Arc<dyn HostNotifier>;
    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()>;
}

/// Unified entry point implemented by every built-in feature and extension.
pub trait NianovaExtension: Send + Sync {
    fn manifest(&self) -> &ExtensionManifest;
    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()>;
    fn deactivate(&self, host: &mut dyn ExtensionHost);
    /// Returns hotkey slots declared by this extension so disabled plugins remain visible in hotkey settings.
    fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
        Vec::new()
    }
    /// Invoked when a setting owned by this extension is updated while active.
    fn on_settings_changed(&self, _host: &dyn ExtensionHost) {}
    /// Returns optional static PNG icon bytes configured by the plugin author at compile time.
    /// When `None`, the host falls back to `manifest().icon_key` or the default plugin icon.
    fn icon_png(&self) -> Option<&[u8]> {
        None
    }
}
