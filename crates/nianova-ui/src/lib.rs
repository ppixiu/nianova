//! gpui-kit UI host, themes, static brand assets, and Nianova desktop views.

pub mod assets;
pub use nianova_design as design;
pub mod format;
pub mod runtime;
mod search_session;
pub mod search_window;
mod settings_about;
mod settings_features;
mod settings_hotkeys;
mod settings_plugins;
pub mod settings_window;
pub mod tray_popover;

pub use assets::{
    apply_theme, apply_theme_with_typography, image_source_from_png_bytes, load_theme_config,
    nianova_icon_png, nianova_icon_source, nianova_mascot_png, nianova_mascot_source, theme_json,
    theme_preview_colors,
};
pub use format::{
    exclusion_rule_kind_from_str, exclusion_rule_kind_label, exclusion_rule_kind_to_str,
    format_bytes, format_category_label, format_timestamp, is_valid_global_hotkey,
    keystroke_to_hotkey_spec, physical_to_logical_bounds, truncate_middle_path,
};
pub use runtime::{
    AppServices, HOTKEY_OCCUPIED_STATUS_MSG, SearchMode, SettingsTab, UiController,
    load_exclusion_config, run_smoke_sequence, seed_preset_exclusions_if_needed,
};
pub use settings_about::{
    UpdateService, UpdateUiState, UpdateViewSnapshot, has_pending_update_badge,
};

#[cfg(test)]
mod phase_b_tests;
#[cfg(test)]
mod tests;
