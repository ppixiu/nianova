//! Application settings persistence and theme identifiers.

use std::collections::{BTreeMap, BTreeSet};

use nianlai_ext_sdk::{ContextMenuPolicy, HotkeySpec, NianlaiError, Result};
use nianlai_store::AppStorage;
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

/// Serializable exclusion rule DTO decoupled from `nianlai-index` and `nianlai-store` rows.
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

/// Persisted application-wide configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinScopeSettings {
    pub user_locations: bool,
    pub installed_apps: bool,
    pub system_tools: bool,
    #[serde(default)]
    pub start_menu_only: bool,
}

impl BuiltinScopeSettings {
    pub const fn enabled() -> Self {
        Self {
            user_locations: true,
            installed_apps: true,
            system_tools: true,
            start_menu_only: false,
        }
    }
}

pub fn migrate_builtin_scopes(settings: &mut AppSettings, settings_existed: bool) -> bool {
    if settings.builtin_scopes.is_some() {
        return false;
    }
    settings.builtin_scopes = Some(if settings_existed {
        BuiltinScopeSettings {
            user_locations: false,
            installed_apps: true,
            system_tools: !settings.index_roots.is_empty(),
            start_menu_only: settings.index_roots.is_empty(),
        }
    } else {
        BuiltinScopeSettings::enabled()
    });
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub theme: ThemeId,
    pub auto_launch: bool,
    pub index_paused: bool,
    pub index_roots: Vec<String>,
    pub builtin_scopes: Option<BuiltinScopeSettings>,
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
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: ThemeId::default(),
            auto_launch: false,
            index_paused: false,
            index_roots: Vec::new(),
            builtin_scopes: None,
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
        serde_json::from_value(value).map(Some).map_err(|err| {
            NianlaiError::Storage(format!("failed to deserialize app settings: {err}"))
        })
    }

    /// Persists settings to `storage.kv("core")`.
    pub fn save(&self, storage: &dyn AppStorage) -> Result<()> {
        let kv = storage.kv(SETTINGS_KV_NAMESPACE)?;
        let value = serde_json::to_value(self).map_err(|err| {
            NianlaiError::Storage(format!("failed to serialize app settings: {err}"))
        })?;
        kv.set_json(SETTINGS_KV_KEY, value)
    }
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
