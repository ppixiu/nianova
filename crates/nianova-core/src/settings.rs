//! Application settings persistence and theme identifiers.

use std::collections::{BTreeMap, BTreeSet};

use nianova_ext_sdk::{ContextMenuPolicy, HotkeySpec, NianovaError, Result};
use nianova_store::AppStorage;
use serde::{Deserialize, Serialize};

const SETTINGS_KV_NAMESPACE: &str = "core";
const SETTINGS_KV_KEY: &str = "app_settings";

/// Default base font size in logical pixels.
pub const DEFAULT_FONT_SIZE: u16 = 16;
/// Minimum allowed base font size in logical pixels.
pub const MIN_FONT_SIZE: u16 = 12;
/// Maximum allowed base font size in logical pixels.
pub const MAX_FONT_SIZE: u16 = 22;
/// Default UI scale percentage.
pub const DEFAULT_UI_SCALE_PERCENT: u16 = 100;
/// Minimum allowed UI scale percentage.
pub const MIN_UI_SCALE_PERCENT: u16 = 85;
/// Maximum allowed UI scale percentage.
pub const MAX_UI_SCALE_PERCENT: u16 = 150;
/// Default auto-clear delay after hiding the search bar (`None` disables auto-clear).
pub const DEFAULT_SEARCH_AUTO_CLEAR_SECS: Option<u32> = Some(60);
/// Maximum allowed auto-clear delay in seconds (24 hours).
pub const MAX_SEARCH_AUTO_CLEAR_SECS: u32 = 86_400;

/// Built-in Material 3 theme identifiers backed by `assets/themes/*.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThemeId {
    #[default]
    Teal,
    Indigo,
    Pink,
    Amber,
    Dark,
    Light,
}

const ALL_THEMES: &[ThemeId] = &[
    ThemeId::Teal,
    ThemeId::Indigo,
    ThemeId::Pink,
    ThemeId::Amber,
    ThemeId::Dark,
    ThemeId::Light,
];

impl ThemeId {
    /// Returns the JSON filename under `assets/themes/`.
    pub fn file_name(&self) -> &'static str {
        match self {
            Self::Teal => "teal.json",
            Self::Indigo => "indigo.json",
            Self::Pink => "pink.json",
            Self::Amber => "amber.json",
            Self::Dark => "dark.json",
            Self::Light => "light.json",
        }
    }

    /// Returns the human-readable Chinese display name.
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Teal => "青绿",
            Self::Indigo => "蓝紫",
            Self::Pink => "樱粉",
            Self::Amber => "琥珀",
            Self::Dark => "深邃",
            Self::Light => "浅色",
        }
    }

    /// Returns `true` for dark-mode themes.
    pub fn is_dark(&self) -> bool {
        matches!(self, Self::Dark)
    }

    /// Returns all available themes in display order.
    pub fn all() -> &'static [ThemeId] {
        ALL_THEMES
    }
}

/// Serializable exclusion rule DTO decoupled from `nianova-index` and `nianova-store` rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRuleSetting {
    pub id: String,
    pub kind: String,
    pub pattern: String,
    pub enabled: bool,
    pub source_pack: Option<String>,
}

/// A selected path relative to its original mounted volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootVolumeBinding {
    pub volume_guid: String,
    pub volume_serial: u32,
    pub relative_path: String,
}

/// Update preferences stored inside [`AppSettings`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    pub auto_check: bool,
    pub auto_download: bool,
    pub skipped_version: Option<String>,
    pub last_checked_ts: Option<i64>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: false,
            skipped_version: None,
            last_checked_ts: None,
        }
    }
}

/// Preset controlling which roots are included in the file index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexScopePreset {
    /// Service mode: all local fixed NTFS volumes; fallback mode: `%USERPROFILE%` + non-system fixed drives.
    #[default]
    SmartAllLocal,
    /// Only the default user folders (Desktop/Documents/Downloads/Pictures/Videos/Music).
    UserOnly,
    /// Only the user-configured `index_roots` directories.
    CustomOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub theme: ThemeId,
    pub auto_launch: bool,
    pub index_paused: bool,
    pub index_roots: Vec<String>,
    pub index_scope_preset: IndexScopePreset,
    pub index_root_bindings: BTreeMap<String, Option<RootVolumeBinding>>,
    pub exclusion_volume_bindings: BTreeMap<String, RootVolumeBinding>,
    pub hotkey_overrides: BTreeMap<String, HotkeySpec>,
    pub enabled_extensions: BTreeSet<String>,
    pub disabled_extensions: BTreeSet<String>,
    pub exclude_hidden: bool,
    pub exclude_system: bool,
    pub max_file_size_bytes: Option<u64>,
    pub quick_search_hotkey: HotkeySpec,
    pub font_family: Option<String>,
    pub font_size: u16,
    pub ui_scale_percent: u16,
    pub context_menu_policy: ContextMenuPolicy,
    pub preview_routes: BTreeMap<String, String>,
    pub update: UpdateSettings,
    #[serde(default = "default_search_auto_clear_secs")]
    pub search_auto_clear_secs: Option<u32>,
    #[serde(default = "default_animations_enabled")]
    pub animations_enabled: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: ThemeId::default(),
            auto_launch: false,
            index_paused: false,
            index_roots: Vec::new(),
            index_scope_preset: IndexScopePreset::default(),
            index_root_bindings: BTreeMap::new(),
            exclusion_volume_bindings: BTreeMap::new(),
            hotkey_overrides: BTreeMap::new(),
            enabled_extensions: BTreeSet::new(),
            disabled_extensions: BTreeSet::new(),
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
            quick_search_hotkey: default_quick_search_hotkey(),
            font_family: None,
            font_size: DEFAULT_FONT_SIZE,
            ui_scale_percent: DEFAULT_UI_SCALE_PERCENT,
            context_menu_policy: ContextMenuPolicy::default(),
            preview_routes: BTreeMap::new(),
            update: UpdateSettings::default(),
            search_auto_clear_secs: DEFAULT_SEARCH_AUTO_CLEAR_SECS,
            animations_enabled: default_animations_enabled(),
        }
    }
}

impl AppSettings {
    /// Returns the clamped effective font size in logical pixels after applying UI scale.
    pub fn effective_font_size_px(&self) -> f32 {
        let base = self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE) as f32;
        let scale = self
            .ui_scale_percent
            .clamp(MIN_UI_SCALE_PERCENT, MAX_UI_SCALE_PERCENT) as f32
            / 100.0;
        (base * scale).clamp(10.0, 32.0)
    }

    /// Loads settings from `storage.kv("core")`, falling back to defaults when absent.
    pub fn load(storage: &dyn AppStorage) -> Result<Self> {
        Ok(Self::load_optional(storage)?.unwrap_or_default())
    }

    /// Distinguishes a first launch from an explicitly saved empty root list.
    pub fn load_optional(storage: &dyn AppStorage) -> Result<Option<Self>> {
        let kv = storage.kv(SETTINGS_KV_NAMESPACE)?;
        let Some(value) = kv.get_json(SETTINGS_KV_KEY)? else {
            return Ok(None);
        };
        let has_preset_field = value
            .get("index_scope_preset")
            .is_some_and(|preset| !preset.is_null());
        let mut settings: Self = serde_json::from_value(value).map_err(|err| {
            NianovaError::Storage(format!("failed to deserialize app settings: {err}"))
        })?;
        // Legacy configs saved before `index_scope_preset` existed keep their custom roots
        // instead of being silently switched to the new `SmartAllLocal` default.
        if !has_preset_field && !settings.index_roots.is_empty() {
            settings.index_scope_preset = IndexScopePreset::CustomOnly;
        }
        Ok(Some(settings))
    }

    /// Persists settings to `storage.kv("core")`.
    pub fn save(&self, storage: &dyn AppStorage) -> Result<()> {
        let kv = storage.kv(SETTINGS_KV_NAMESPACE)?;
        let value = serde_json::to_value(self).map_err(|err| {
            NianovaError::Storage(format!("failed to serialize app settings: {err}"))
        })?;
        kv.set_json(SETTINGS_KV_KEY, value)
    }
}

fn default_search_auto_clear_secs() -> Option<u32> {
    DEFAULT_SEARCH_AUTO_CLEAR_SECS
}

fn default_animations_enabled() -> bool {
    true
}

pub(crate) fn default_quick_search_hotkey() -> HotkeySpec {
    HotkeySpec {
        ctrl: false,
        alt: true,
        shift: false,
        meta: false,
        key: "Space".into(),
    }
}
