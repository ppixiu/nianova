//! Core extension lifecycle and host registration traits.

use std::sync::Arc;

use crate::contributions::{
    CommandContribution, ContextActionContribution, HotkeyContribution, PreviewProvider,
    SearchProvider, SettingField, TrayEntryContribution,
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
    fn register_tray_entry(&mut self, contribution: TrayEntryContribution) -> Result<()>;
    fn register_settings_schema(&mut self, fields: Vec<SettingField>) -> Result<()>;
    fn storage(&self) -> &dyn ExtensionStorage;
    fn emit_command(&self, command_id: &str, payload: Option<&str>) -> Result<()>;
}

/// Unified entry point implemented by every built-in feature and extension.
pub trait NianlaiExtension: Send + Sync {
    fn manifest(&self) -> &ExtensionManifest;
    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()>;
    fn deactivate(&self, host: &mut dyn ExtensionHost);
}
