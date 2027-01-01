//! Extension host, contribution registries, settings, hotkey manager, and event bus.

pub mod core_module;
pub mod events;
pub mod host;
pub mod hotkeys;
pub mod settings;

pub use core_module::{
    CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME,
    CMD_FILE_REVEAL, CMD_FILE_RUN_AS_ADMIN, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN,
    CoreCommandCallback, CoreExtension, EXT_CORE_ID, core_context_actions,
};
pub use events::{CoreEvent, EventBus, SubscriptionId};
pub use host::{ExtensionManager, ExtensionStatus};
pub use hotkeys::{HotkeyBinding, HotkeyManager};
pub use settings::{
    AppSettings, DEFAULT_FONT_SIZE, DEFAULT_SEARCH_AUTO_CLEAR_SECS, DEFAULT_UI_SCALE_PERCENT,
    ExclusionRuleSetting, IndexScopePreset, MAX_FONT_SIZE, MAX_SEARCH_AUTO_CLEAR_SECS,
    MAX_UI_SCALE_PERCENT, MIN_FONT_SIZE, MIN_UI_SCALE_PERCENT, RootVolumeBinding, ThemeId,
    UpdateSettings,
};

#[cfg(test)]
mod tests;
