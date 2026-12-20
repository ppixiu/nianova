//! Core extension lifecycle and host registration traits.

use std::sync::Arc;

use crate::contributions::{
    CommandContribution, ContextActionContribution, HostCapability, HostClipboard, HostFileReader,
    HostNotifier, HostThumbnailProvider, HotkeyContribution, PreviewProvider, SearchProvider,
    SettingField, TrayEntryContribution,
};
use crate::error::Result;
use crate::manifest::ExtensionManifest;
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
    /// Returns a permission-checked read-only file handle if the extension declares `FileRead`.
    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>>;
    /// Returns a permission-checked thumbnail handle if the extension declares `FileRead`.
    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>>;
    /// Returns a feedback handle scoped to this extension's active generation.
    fn notifier(&self) -> Arc<dyn HostNotifier>;
    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()>;
}

/// Unified entry point implemented by every built-in feature and extension.
pub trait NianlaiExtension: Send + Sync {
    fn manifest(&self) -> &ExtensionManifest;
    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()>;
    fn deactivate(&self, host: &mut dyn ExtensionHost);
    /// Returns hotkey slots declared by this extension so disabled plugins remain visible in hotkey settings.
    fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
        Vec::new()
    }
    /// Invoked when a setting owned by this extension is updated while active.
    fn on_settings_changed(&self, _host: &dyn ExtensionHost) {}
}
