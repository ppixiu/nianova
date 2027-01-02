//! Shared UI runtime services, window coordinator, and smoke-test driver.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, DisplayId, Entity, Pixels,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    open_window, px, size,
};
use nianova_core::{
    AppSettings, CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_REVEAL,
    CMD_FILE_RUN_AS_ADMIN, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN, CoreEvent,
    EventBus, ExtensionManager, IndexScopePreset, MAX_FONT_SIZE, MAX_SEARCH_AUTO_CLEAR_SECS,
    MAX_UI_SCALE_PERCENT, MIN_FONT_SIZE, MIN_UI_SCALE_PERCENT, RootVolumeBinding, SubscriptionId,
    ThemeId,
};
use nianova_ext_sdk::{
    ContextMenuPolicy, FileEntry, HotkeySpec, NianovaError, ScreenMonitor, ScreenRect,
    StorageBucket,
};
use nianova_index::{
    BoundRoot, ExclusionConfig, ExclusionMatcher, ExclusionRule, HybridIndexEngine, RuleDiff,
    preset_rule_packs,
};
use nianova_platform::{
    AppDiscoveryBatch, AppDiscoverySource, AutoLaunchBackend, DiscoveredApp, FileOpsBackend,
    GlobalHotkeyBackend, NativeCaptureBorder, PhysRect, PlatformVolumes, PlatformWindow,
    PlatformWindowShim as _, ThumbnailProvider, VolumeBackend, VolumeDescriptor, VolumeIdentity,
    WindowCornerStyle, compute_cursor_popup_rect, compute_search_rects, compute_tray_popover_rect,
    dp_to_px, merge_app_discovery,
};
use nianova_store::{AppStorage, ExclusionRuleRecord};
use nianova_ui_sdk::{
    CaptureBorder, ExtensionUiContext, HostWindowActions, PopupWindowPlacement,
    RestoreCaptureWindows, UiContributionRegistry, WindowAnchorRect, WindowCornerPreference,
    WindowSlotContext, set_desktop_capture_window_hiding,
};
use parking_lot::RwLock;

use crate::assets::apply_theme_with_typography;
use crate::format::{
    exclusion_rule_kind_from_str, exclusion_rule_kind_to_str, physical_to_logical_bounds,
};
use crate::search_window::SearchView;
use crate::settings_window::SettingsView;
use crate::tray_popover::{POPOVER_WIDTH_DP, TrayPopoverView, compute_tray_popover_height};

const TRAY_BLUR_DEBOUNCE: Duration = Duration::from_millis(150);
const SETTINGS_WIDTH_DP: f32 = 920.0;
const SETTINGS_HEIGHT_DP: f32 = 620.0;
const SETTINGS_MIN_WIDTH_DP: f32 = 760.0;
const SETTINGS_MIN_HEIGHT_DP: f32 = 520.0;
const EXCLUSIONS_SEEDED_KEY: &str = "exclusions_seeded";
const EXCLUSIONS_PRESET_VERSION_KEY: &str = "exclusions_preset_version";
const CURRENT_EXCLUSIONS_PRESET_VERSION: u64 = 3;
/// User-facing status hint shown when one or more global hotkeys fail OS registration.
pub const HOTKEY_OCCUPIED_STATUS_MSG: &str =
    "部分全局快捷键被占用，可在「设置 → 功能 → 快捷键」重试";

/// Active tab inside [`SettingsView`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Indexing,
    Features,
    Appearance,
    Plugins,
    About,
}

const ALL_SETTINGS_TABS: &[SettingsTab] = &[
    SettingsTab::General,
    SettingsTab::Indexing,
    SettingsTab::Features,
    SettingsTab::Appearance,
    SettingsTab::Plugins,
    SettingsTab::About,
];

impl SettingsTab {
    /// Returns the Chinese navigation label for this tab.
    pub fn label(&self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::Indexing => "索引",
            Self::Features => "功能",
            Self::Appearance => "外观",
            Self::Plugins => "插件",
            Self::About => "关于",
        }
    }

    /// Returns all settings tabs in navigation order.
    pub fn all() -> &'static [SettingsTab] {
        ALL_SETTINGS_TABS
    }
}

/// Display mode of the single-instance search window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Quick,
    Full,
}

/// Runtime dependencies injected from `apps/nianova-app` into the UI layer.
pub struct AppServices {
    pub storage: Arc<dyn AppStorage>,
    pub ext_manager: Arc<RwLock<ExtensionManager>>,
    pub ui_contributions: Arc<RwLock<UiContributionRegistry>>,
    pub index_engine: Arc<HybridIndexEngine>,
    pub settings: RwLock<AppSettings>,
    pub file_ops: Arc<dyn FileOpsBackend>,
    pub search_locations: nianova_platform::DefaultSearchLocations,
    pub thumbnails: Arc<dyn ThumbnailProvider>,
    pub autolaunch: Option<Arc<AutoLaunchBackend>>,
    pub hotkeys: Option<Rc<GlobalHotkeyBackend>>,
    pub events: EventBus,
    pub updater: Option<Arc<dyn crate::settings_about::UpdateService>>,
    pub mru_cache: MruUsageCache,
}

/// Thread-safe in-memory cache of MRU candidates shared by search ranking queries.
#[derive(Clone, Default)]
pub struct MruUsageCache {
    inner: Arc<RwLock<Option<Arc<Vec<nianova_store::MruEntry>>>>>,
}

impl MruUsageCache {
    /// Returns cached MRU records, querying SQLite at most once per invalidation.
    pub fn candidates(&self, storage: &dyn AppStorage) -> Arc<Vec<nianova_store::MruEntry>> {
        if let Some(cached) = self.inner.read().as_ref() {
            return Arc::clone(cached);
        }
        let entries = Arc::new(storage.db().list_usage_candidates(5000).unwrap_or_default());
        *self.inner.write() = Some(Arc::clone(&entries));
        entries
    }

    /// Marks the cached MRU snapshot stale after a usage write.
    pub fn invalidate(&self) {
        *self.inner.write() = None;
    }
}

impl AppServices {
    /// Returns shared MRU usage candidates for ranking context construction.
    pub fn mru_candidates(&self) -> Arc<Vec<nianova_store::MruEntry>> {
        self.mru_cache.candidates(self.storage.as_ref())
    }

    /// Invalidates the cached MRU snapshot after MRU writes.
    pub fn invalidate_mru_cache(&self) {
        self.mru_cache.invalidate();
    }
}

fn exclusion_rules_to_records(rules: &[ExclusionRule]) -> Vec<ExclusionRuleRecord> {
    let now = chrono::Utc::now().timestamp_millis();
    rules
        .iter()
        .enumerate()
        .map(|(idx, rule)| ExclusionRuleRecord {
            id: rule.id.clone(),
            kind: exclusion_rule_kind_to_str(rule.kind).to_owned(),
            pattern: rule.pattern.clone(),
            enabled: rule.enabled,
            source_pack: rule.source_pack.clone(),
            created_at: now + idx as i64,
        })
        .collect()
}

/// Seeds fresh databases and adds missing system rules on preset upgrades.
pub fn seed_preset_exclusions_if_needed(storage: &dyn AppStorage) -> Result<bool> {
    let db = storage.db();
    let already_seeded = db
        .get_app_setting(EXCLUSIONS_SEEDED_KEY)?
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let version = db
        .get_app_setting(EXCLUSIONS_PRESET_VERSION_KEY)?
        .and_then(|v| v.as_u64())
        .unwrap_or_default();
    if already_seeded && version >= CURRENT_EXCLUSIONS_PRESET_VERSION {
        return Ok(false);
    }

    let mut existing = db.list_exclusion_rules()?;
    let presets = if already_seeded {
        let ids: std::collections::HashSet<_> =
            existing.iter().map(|rule| rule.id.as_str()).collect();
        let mut system_rules = existing
            .iter()
            .filter(|rule| rule.id.starts_with("preset.sys."));
        let system_pack_disabled = system_rules
            .next()
            .is_some_and(|first| !first.enabled && system_rules.all(|rule| !rule.enabled));
        preset_rule_packs()
            .into_iter()
            .filter(|rule| {
                rule.id.starts_with("preset.sys.")
                    && (version < 2 || rule.id.starts_with("preset.sys.v3."))
                    && !ids.contains(rule.id.as_str())
            })
            .map(|mut rule| {
                if system_pack_disabled && rule.id.starts_with("preset.sys.v3.") {
                    rule.enabled = false;
                }
                rule
            })
            .collect()
    } else if existing.is_empty() {
        preset_rule_packs()
    } else {
        Vec::new()
    };
    let added_any = !presets.is_empty();
    if added_any {
        existing.extend(exclusion_rules_to_records(&presets));
        db.replace_exclusion_rules(&existing)?;
    }
    db.set_app_setting(
        EXCLUSIONS_PRESET_VERSION_KEY,
        &serde_json::json!(CURRENT_EXCLUSIONS_PRESET_VERSION),
    )?;
    if !already_seeded {
        db.set_app_setting(EXCLUSIONS_SEEDED_KEY, &serde_json::json!(true))?;
    }
    Ok(added_any)
}

pub struct ResolvedSearchScope {
    pub file_roots: Vec<PathBuf>,
    pub apps: nianova_platform::AppDiscoveryOptions,
}

pub fn resolve_search_scope(
    settings: &AppSettings,
    locations: &nianova_platform::DefaultSearchLocations,
) -> ResolvedSearchScope {
    resolve_search_scope_for_mode(settings, locations, false)
}

pub fn resolve_search_scope_for_mode(
    settings: &AppSettings,
    locations: &nianova_platform::DefaultSearchLocations,
    service_connected: bool,
) -> ResolvedSearchScope {
    let mut roots = default_scope_paths(settings.index_scope_preset, locations, service_connected);
    roots.extend(settings.index_roots.iter().map(PathBuf::from));
    ResolvedSearchScope {
        file_roots: nianova_index::plan_root_change(&[], &roots).roots,
        apps: nianova_platform::AppDiscoveryOptions {
            include_registered: true,
            start_menu: locations.start_menu.clone(),
            install_roots: locations.install_roots.clone(),
            system_dir: locations.system_dir.clone(),
        },
    }
}

/// Preset-driven default roots (excluding manual `settings.index_roots`).
fn default_scope_paths(
    preset: IndexScopePreset,
    locations: &nianova_platform::DefaultSearchLocations,
    service_connected: bool,
) -> Vec<PathBuf> {
    match preset {
        IndexScopePreset::SmartAllLocal => {
            if service_connected && !locations.fixed_ntfs_drives.is_empty() {
                let mut paths = locations.fixed_ntfs_drives.clone();
                paths.extend(locations.user_roots.iter().cloned());
                paths
            } else {
                let mut paths = Vec::new();
                if let Some(profile) = &locations.user_profile {
                    paths.push(profile.clone());
                }
                paths.extend(locations.fixed_data_drives.iter().cloned());
                paths.extend(locations.user_roots.iter().cloned());
                paths
            }
        }
        IndexScopePreset::UserOnly => locations.user_roots.clone(),
        IndexScopePreset::CustomOnly => Vec::new(),
    }
}

fn discover_catalog(
    file_ops: &dyn FileOpsBackend,
    opts: &nianova_platform::AppDiscoveryOptions,
    matcher: &ExclusionMatcher,
) -> Vec<AppDiscoveryBatch> {
    let mut batches = file_ops.discover_app_batches(opts, &|candidate| {
        let name = candidate
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if candidate.is_root {
            return !matcher.should_exclude_root_dir(candidate.path, &name);
        }
        let (hidden, system) = candidate.attributes();
        if candidate.metadata.is_dir() {
            !matcher.should_exclude_dir(candidate.path, &name, hidden, system)
        } else {
            let ext = candidate
                .path
                .extension()
                .unwrap_or_default()
                .to_string_lossy();
            !matcher.should_exclude_file(
                candidate.path,
                &name,
                &ext,
                candidate.metadata.len(),
                hidden,
                system,
            )
        }
    });
    for batch in &mut batches {
        batch
            .entries
            .retain(|app| launcher_is_allowed(app, matcher));
    }
    batches
}

pub(crate) fn launcher_is_allowed(
    app: &nianova_platform::DiscoveredApp,
    matcher: &ExclusionMatcher,
) -> bool {
    fn dir_allowed(path: &Path, matcher: &ExclusionMatcher) -> bool {
        path.file_name()
            .is_some_and(|name| !matcher.should_exclude_root_dir(path, &name.to_string_lossy()))
    }
    if !dir_allowed(&app.root, matcher) {
        return false;
    }
    if let Some(target) = &app.launch_target
        && target.paths().any(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            matcher.should_exclude_file(
                path,
                &name,
                &ext,
                target.size_bytes,
                target.is_hidden,
                target.is_system,
            )
        })
    {
        return false;
    }
    app.file()
        .is_none_or(|entry| !matcher.should_exclude_entry(entry))
}

pub(crate) fn launch_and_record(
    launch: impl FnOnce() -> nianova_ext_sdk::Result<()>,
    record: impl FnOnce(),
) -> nianova_ext_sdk::Result<()> {
    launch()?;
    record();
    Ok(())
}

pub(crate) const SHELL_APP_ACTION_OPEN: &str = "shell_app.open";
pub(crate) const SHELL_APP_ACTION_RUN_AS_ADMIN: &str = "shell_app.run_as_admin";
pub(crate) const SHELL_APP_ACTION_REVEAL: &str = "shell_app.reveal";
pub(crate) const SHELL_APP_ACTION_COPY_PATH: &str = "shell_app.copy_path";
pub(crate) const SHELL_APP_ACTION_COPY_AUMID: &str = "shell_app.copy_aumid";

#[derive(Clone, Debug)]
pub(crate) struct ShellAppMenuInfo {
    pub aumid: String,
    pub target_path: Option<PathBuf>,
    pub install_dir: Option<PathBuf>,
}

enum ShellRevealTarget {
    Reveal(PathBuf),
    OpenDir(PathBuf),
}

#[derive(Default)]
struct LauncherCatalog {
    generation: u64,
    running: bool,
    last_refresh: Option<Instant>,
    sources: Vec<AppDiscoveryBatch>,
    apps: Vec<DiscoveredApp>,
}

impl LauncherCatalog {
    fn replace(&mut self, generation: u64, mut batches: Vec<AppDiscoveryBatch>) -> bool {
        if self.generation != generation {
            return false;
        }
        let registry_incomplete = batches
            .iter()
            .any(|batch| batch.source == AppDiscoverySource::Registry && !batch.complete);
        for mut previous in self.sources.drain(..) {
            if let Some(batch) = batches
                .iter_mut()
                .find(|batch| batch.source == previous.source)
            {
                if !batch.complete {
                    // Prefer newly observed metadata, preserving unobserved entries when a source fails.
                    let mut seen = batch
                        .entries
                        .iter()
                        .map(DiscoveredApp::identity)
                        .collect::<std::collections::HashSet<_>>();
                    batch.entries.extend(
                        previous
                            .entries
                            .drain(..)
                            .filter(|app| seen.insert(app.identity())),
                    );
                }
            } else if registry_incomplete
                && matches!(previous.source, AppDiscoverySource::Install(_))
            {
                batches.push(previous);
            }
        }
        self.apps = merge_app_discovery(&batches);
        self.sources = batches;
        self.running = false;
        self.last_refresh = Some(Instant::now());
        true
    }

    fn invalidate_and_prune(&mut self, matcher: &ExclusionMatcher) {
        self.generation = self.generation.wrapping_add(1);
        self.running = false;
        self.last_refresh = None;
        for source in &mut self.sources {
            source
                .entries
                .retain(|app| launcher_is_allowed(app, matcher));
        }
        self.apps = merge_app_discovery(&self.sources);
    }

    fn publish(&self, engine: &HybridIndexEngine) {
        use nianova_platform::DiscoveredAppTarget;
        engine.set_launcher_apps(
            self.apps
                .iter()
                .map(|app| match &app.target {
                    DiscoveredAppTarget::File(entry) => nianova_index::LauncherApp::File {
                        entry: entry.clone(),
                        activity_ts: app.activity_ts,
                    },
                    DiscoveredAppTarget::Shell {
                        aumid,
                        display_name,
                    } => {
                        let install_dir = (!app.root.as_os_str().is_empty())
                            .then(|| app.root.to_string_lossy().into_owned());
                        let target_path = app
                            .launch_target
                            .as_ref()
                            .map(|target| target.path.to_string_lossy().into_owned());
                        nianova_index::LauncherApp::Shell {
                            aumid: aumid.clone(),
                            display_name: display_name.clone(),
                            activity_ts: app.activity_ts,
                            install_dir,
                            target_path,
                        }
                    }
                })
                .collect(),
        );
    }
}

#[cfg(test)]
pub fn discover_scope_apps(
    file_ops: &dyn FileOpsBackend,
    opts: &nianova_platform::AppDiscoveryOptions,
    config: &ExclusionConfig,
) -> Vec<FileEntry> {
    let matcher = ExclusionMatcher::compile(config).unwrap();
    merge_app_discovery(&discover_catalog(file_ops, opts, &matcher))
        .into_iter()
        .filter_map(|app| app.file().cloned())
        .collect()
}

pub fn effective_bound_roots(
    settings: &mut AppSettings,
    locations: &nianova_platform::DefaultSearchLocations,
    observed: &[VolumeDescriptor],
) -> Vec<BoundRoot> {
    effective_bound_roots_for_mode(settings, locations, observed, false)
}

pub fn effective_bound_roots_for_mode(
    settings: &mut AppSettings,
    locations: &nianova_platform::DefaultSearchLocations,
    observed: &[VolumeDescriptor],
    service_connected: bool,
) -> Vec<BoundRoot> {
    let custom_bound = configured_bound_roots(settings, observed);
    let mut paths = default_scope_paths(settings.index_scope_preset, locations, service_connected);
    paths.extend(custom_bound.iter().map(|b| b.configured_path.clone()));
    let merged = nianova_index::plan_root_change(&[], &paths).roots;
    merged
        .into_iter()
        .map(|path| {
            let key = normalize_path_key(&path);
            custom_bound
                .iter()
                .find(|b| normalize_path_key(&b.configured_path) == key)
                .cloned()
                .unwrap_or_else(|| BoundRoot::bind(path, observed))
        })
        .collect()
}

/// Snapshot of local volumes and index backend statuses for the settings UI.
#[derive(Clone, Debug, Default)]
pub struct VolumeOverviewSnapshot {
    pub volumes: Vec<VolumeDescriptor>,
    pub statuses: Vec<nianova_index::VolumeBackendStatusDto>,
    pub service_connected: bool,
    pub file_roots: Vec<PathBuf>,
    pub max_file_size_set: bool,
}

fn normalize_path_key(path: &Path) -> String {
    let input = nianova_platform::volumes::normal_drive_path(path);
    let key = input
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned();
    key.to_lowercase()
}

pub fn configured_bound_roots(
    settings: &mut AppSettings,
    observed: &[VolumeDescriptor],
) -> Vec<BoundRoot> {
    settings
        .index_root_bindings
        .retain(|path, _| settings.index_roots.contains(path));
    settings
        .index_roots
        .iter()
        .map(|path| {
            let binding = settings
                .index_root_bindings
                .entry(path.clone())
                .or_insert_with(|| {
                    let bound = BoundRoot::bind(PathBuf::from(path), observed);
                    bound.volume.map(|volume| RootVolumeBinding {
                        volume_guid: volume.guid,
                        volume_serial: volume.serial,
                        relative_path: bound.relative_path.to_string_lossy().into_owned(),
                    })
                });
            to_bound_root(PathBuf::from(path), binding.as_ref())
        })
        .collect()
}

fn to_bound_root(path: PathBuf, binding: Option<&RootVolumeBinding>) -> BoundRoot {
    BoundRoot {
        configured_path: path,
        volume: binding.map(|b| VolumeIdentity {
            guid: b.volume_guid.clone(),
            serial: b.volume_serial,
        }),
        relative_path: binding
            .map(|b| PathBuf::from(&b.relative_path))
            .unwrap_or_default(),
    }
}

pub fn configured_bound_exclusions(
    settings: &mut AppSettings,
    config: &ExclusionConfig,
    observed: &[VolumeDescriptor],
) -> Vec<(String, BoundRoot)> {
    settings
        .exclusion_volume_bindings
        .retain(|id, _| config.rules.iter().any(|rule| &rule.id == id));
    config
        .rules
        .iter()
        .filter_map(|rule| {
            let path = PathBuf::from(&rule.pattern);
            if rule.kind != nianova_index::ExclusionRuleKind::Directory
                || !path.is_absolute()
                || rule.id.starts_with("runtime.")
            {
                return None;
            }
            if let Some(binding) = settings.exclusion_volume_bindings.get(&rule.id) {
                return Some((rule.id.clone(), to_bound_root(path, Some(binding))));
            }
            let bound = BoundRoot::bind(path, observed);
            let volume = bound.volume.as_ref()?;
            settings.exclusion_volume_bindings.insert(
                rule.id.clone(),
                RootVolumeBinding {
                    volume_guid: volume.guid.clone(),
                    volume_serial: volume.serial,
                    relative_path: bound.relative_path.to_string_lossy().into_owned(),
                },
            );
            Some((rule.id.clone(), bound))
        })
        .collect()
}

/// Keep runtime writes out of the watcher without exposing internal paths as editable rules.
pub fn effective_exclusions(
    storage: &dyn AppStorage,
    mut config: ExclusionConfig,
) -> ExclusionConfig {
    let cache_dir = storage.info().bucket_dir(StorageBucket::Cache);
    for (id, path) in [
        ("runtime.index-cache", cache_dir.join("index")),
        ("runtime.index-mmap", cache_dir.join("index-mmap")),
        ("runtime.thumbnails", cache_dir.join("thumbnails")),
        ("runtime.app-icons", cache_dir.join("app-icons")),
        (
            "runtime.data",
            storage.info().bucket_dir(StorageBucket::Data),
        ),
        (
            "runtime.temp",
            storage.info().bucket_dir(StorageBucket::Temp),
        ),
        (
            "runtime.logs",
            storage.info().bucket_dir(StorageBucket::Logs),
        ),
    ] {
        config.rules.push(ExclusionRule {
            id: id.to_owned(),
            kind: nianova_index::ExclusionRuleKind::Directory,
            pattern: path.to_string_lossy().into_owned(),
            enabled: true,
            source_pack: None,
        });
    }
    config
}

/// Loads the persisted [`ExclusionConfig`] from SQLite rows and [`AppSettings`].
pub fn load_exclusion_config(storage: &dyn AppStorage, settings: &AppSettings) -> ExclusionConfig {
    let rows = storage.db().list_exclusion_rules().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "failed to load exclusion rules; using empty list");
        Vec::new()
    });
    let rules = rows
        .into_iter()
        .map(|row| ExclusionRule {
            id: row.id,
            kind: exclusion_rule_kind_from_str(&row.kind),
            pattern: row.pattern,
            enabled: row.enabled,
            source_pack: row.source_pack,
        })
        .collect();
    ExclusionConfig {
        rules,
        exclude_hidden: settings.exclude_hidden,
        exclude_system: settings.exclude_system,
        max_file_size_bytes: settings.max_file_size_bytes,
    }
}

pub(crate) fn select_display_id<T: Copy>(
    displays: &[(T, Bounds<Pixels>, Bounds<Pixels>)],
    target_logical: Bounds<Pixels>,
) -> Option<T> {
    let center = target_logical.center();
    let dist_sq = |bounds: &Bounds<Pixels>| -> f32 {
        let dc = bounds.center();
        let dx = f32::from(center.x - dc.x);
        let dy = f32::from(center.y - dc.y);
        dx * dx + dy * dy
    };

    displays
        .iter()
        .filter(|(_, visible, full)| visible.contains(&center) || full.contains(&center))
        .min_by(|a, b| dist_sq(&a.2).total_cmp(&dist_sq(&b.2)))
        .or_else(|| {
            displays
                .iter()
                .min_by(|a, b| dist_sq(&a.2).total_cmp(&dist_sq(&b.2)))
        })
        .map(|(id, _, _)| *id)
}

fn find_display_for_rect(target_phys: PhysRect, target_dpi: u32, cx: &App) -> Option<DisplayId> {
    let target_logical = physical_to_logical_bounds(target_phys, target_dpi);
    let displays: Vec<(DisplayId, Bounds<Pixels>, Bounds<Pixels>)> = cx
        .displays()
        .into_iter()
        .map(|d| (d.id(), d.visible_bounds(), d.bounds()))
        .collect();
    select_display_id(&displays, target_logical).or_else(|| cx.primary_display().map(|d| d.id()))
}

fn find_display_for_phys_rect(
    target_phys: PhysRect,
    target_dpi: u32,
    cx: &App,
) -> Option<DisplayId> {
    let center_x = target_phys.x + target_phys.w / 2;
    let center_y = target_phys.y + target_phys.h / 2;
    if let Some(monitor_id) = PlatformWindow::monitor_id_for_point(center_x, center_y)
        && let Some(display) = cx
            .displays()
            .into_iter()
            .find(|d| u64::from(d.id()) == monitor_id)
    {
        return Some(display.id());
    }
    find_display_for_rect(target_phys, target_dpi, cx)
}

/// Formats a hotkey registration error into concise user-facing Chinese without English codes.
pub(crate) fn format_hotkey_error_zh(err: &NianovaError) -> String {
    match err {
        NianovaError::InvalidInput(_) => "不支持该按键组合".to_owned(),
        NianovaError::Conflict(_) => "与其他快捷键冲突".to_owned(),
        NianovaError::NotFound(_) => "未找到对应的快捷键配置".to_owned(),
        NianovaError::Platform(_) => "已被其他程序占用".to_owned(),
        _ => "注册失败，请更换组合键".to_owned(),
    }
}

pub(crate) struct PlatformHostWindowActions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureWindowSuppression<T> {
    ExcludedFromCapture(T),
    Hidden(T),
}

pub(crate) fn suppress_visible_windows_for_capture<T: Copy>(
    windows: impl IntoIterator<Item = T>,
    visible: impl Fn(T) -> bool,
    exclude_from_capture: impl Fn(T) -> bool,
    include_in_capture: impl Fn(T),
    hide: impl Fn(T),
    show: impl Fn(T),
) -> nianova_ext_sdk::Result<Vec<CaptureWindowSuppression<T>>> {
    let mut suppressed = Vec::new();
    for window in windows.into_iter().filter(|&window| visible(window)) {
        if exclude_from_capture(window) {
            suppressed.push(CaptureWindowSuppression::ExcludedFromCapture(window));
            continue;
        }
        hide(window);
        if visible(window) {
            for item in suppressed {
                match item {
                    CaptureWindowSuppression::ExcludedFromCapture(w) => include_in_capture(w),
                    CaptureWindowSuppression::Hidden(w) => show(w),
                }
            }
            return Err(NianovaError::Platform(
                "无法隐藏 Nianova 窗口以进行截图".into(),
            ));
        }
        suppressed.push(CaptureWindowSuppression::Hidden(window));
    }
    Ok(suppressed)
}

pub(crate) fn restore_suppressed_capture_windows<T>(
    suppressed: impl IntoIterator<Item = CaptureWindowSuppression<T>>,
    still_open: impl Fn(&T) -> bool,
    include_in_capture: impl Fn(T),
    should_show: impl Fn(&T) -> bool,
    show: impl Fn(T),
) {
    for item in suppressed {
        match item {
            CaptureWindowSuppression::ExcludedFromCapture(window) if still_open(&window) => {
                include_in_capture(window);
            }
            CaptureWindowSuppression::Hidden(window)
                if still_open(&window) && should_show(&window) =>
            {
                show(window);
            }
            _ => {}
        }
    }
}

fn capture_hwnd(handle: AnyWindowHandle, cx: &mut App) -> Option<isize> {
    handle
        .update(cx, |_, window, _| PlatformWindow::extract_hwnd(window))
        .ok()
        .flatten()
}

fn show_capture_window(
    window: AnyWindowHandle,
    monitor: ScreenMonitor,
    role: &'static str,
    capture_region: Option<ScreenRect>,
    focus: bool,
    cx: &mut App,
) -> gpui_kit::Task<nianova_ext_sdk::Result<()>> {
    cx.spawn(async move |cx| {
        let hwnd = cx.update(|cx| capture_hwnd(window, cx));
        let expected = monitor.bounds;
        let failure = |step, native_error| {
            let actual = hwnd.and_then(PlatformWindow::get_client_rect_phys);
            let actual_dpi = hwnd.map(PlatformWindow::dpi_for_window);
            tracing::warn!(
                role,
                monitor_id = monitor.id,
                expected_dpi = monitor.dpi,
                ?actual_dpi,
                ?expected,
                ?actual,
                step,
                native_error,
                "capture surface setup failed"
            );
            NianovaError::Platform(format!("无法就绪截图窗口（{role} / {step}）"))
        };
        let hwnd = hwnd.ok_or_else(|| failure("HWND", 0))?;
        let (Ok(w), Ok(h)) = (
            i32::try_from(expected.width),
            i32::try_from(expected.height),
        ) else {
            return Err(failure("client size", 0));
        };
        let rect = PhysRect {
            x: expected.x,
            y: expected.y,
            w,
            h,
        };
        let set_error = capture_region.and_then(|_| try_capture_exclusion(hwnd));
        // Native sizing and visibility changes can synchronously call GPUI.
        if !PlatformWindow::set_client_bounds_phys(hwnd, rect, monitor.dpi) {
            return Err(failure(
                "initial client bounds",
                PlatformWindow::last_window_error(),
            ));
        }
        if !PlatformWindow::show_window_without_activation(hwnd) {
            return Err(failure(
                "show without activation",
                PlatformWindow::last_window_error(),
            ));
        }
        if !PlatformWindow::set_client_bounds_phys(hwnd, rect, monitor.dpi) {
            return Err(failure(
                "visible client bounds",
                PlatformWindow::last_window_error(),
            ));
        }
        if let Some(region) = capture_region {
            // Use the actual outer rectangle for the isolation check. A missing rectangle
            // cannot establish that the control stays out of the captured pixels.
            let isolated = PlatformWindow::get_window_rect_phys(hwnd)
                .is_some_and(|outer| capture_rects_disjoint(outer, region));
            if !verify_capture_exclusion(hwnd, role, monitor, set_error, isolated) {
                PlatformWindow::hide_window(hwnd);
                return Err(NianovaError::Platform(
                    "控制栏会覆盖选区且无法确认捕获排除，请缩小选区后重试".into(),
                ));
            }
        }
        if focus {
            PlatformWindow::force_foreground(hwnd);
        }
        if role != "overlay" {
            tracing::debug!(
                role, monitor_id = monitor.id, expected_dpi = monitor.dpi,
                actual_dpi = PlatformWindow::dpi_for_window(hwnd), ?expected,
                actual = ?PlatformWindow::get_client_rect_phys(hwnd), "capture surface ready"
            );
        }
        Ok(())
    })
}

fn capture_rects_disjoint(outer: PhysRect, region: ScreenRect) -> bool {
    let (x, y) = (i64::from(outer.x), i64::from(outer.y));
    let (left, top) = (i64::from(region.x), i64::from(region.y));
    outer.w > 0
        && outer.h > 0
        && (x + i64::from(outer.w) <= left
            || left + i64::from(region.width) <= x
            || y + i64::from(outer.h) <= top
            || top + i64::from(region.height) <= y)
}

fn try_capture_exclusion(hwnd: isize) -> Option<u32> {
    (!PlatformWindow::set_window_excluded_from_capture(hwnd, true))
        .then(PlatformWindow::last_window_error)
}

fn verify_capture_exclusion(
    hwnd: isize,
    role: &'static str,
    monitor: ScreenMonitor,
    set_error: Option<u32>,
    isolated: bool,
) -> bool {
    let readback = PlatformWindow::window_capture_exclusion(hwnd);
    let status = match readback {
        Ok(true) => "verified",
        Ok(false) => "not effective",
        Err(_) => "unknown",
    };
    if set_error.is_some() || readback != Ok(true) {
        tracing::warn!(
            role, monitor_id = monitor.id, expected_dpi = monitor.dpi,
            actual_dpi = PlatformWindow::dpi_for_window(hwnd), expected = ?monitor.bounds,
            actual = ?PlatformWindow::get_client_rect_phys(hwnd),
            step = "capture exclusion", ?set_error, read_error = ?readback.err(),
            status, isolated, "capture surface exclusion diagnostic"
        );
    }
    isolated || readback == Ok(true)
}

impl HostWindowActions for PlatformHostWindowActions {
    fn set_window_excluded_from_capture(
        &self,
        window: &Window,
        excluded: bool,
        _cx: &mut App,
    ) -> bool {
        PlatformWindow::extract_hwnd(window)
            .is_some_and(|hwnd| PlatformWindow::set_window_excluded_from_capture(hwnd, excluded))
    }

    fn set_window_click_through(
        &self,
        window: &Window,
        click_through: bool,
        _cx: &mut App,
    ) -> bool {
        PlatformWindow::extract_hwnd(window)
            .is_some_and(|hwnd| PlatformWindow::set_window_click_through(hwnd, click_through))
    }

    fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
        let (work, dpi) = PlatformWindow::monitor_work_area_and_dpi_for_cursor();
        if work.w <= 0 || work.h <= 0 {
            return None;
        }
        let effective_dpi = if dpi == 0 { 96 } else { dpi };
        let logical = physical_to_logical_bounds(work, effective_dpi);
        Some(WindowAnchorRect {
            x: f32::from(logical.origin.x),
            y: f32::from(logical.origin.y),
            w: f32::from(logical.size.width),
            h: f32::from(logical.size.height),
            dpi: effective_dpi,
        })
    }

    fn force_foreground_window(&self, window: &Window, cx: &mut App) {
        if let Some(hwnd) = PlatformWindow::extract_hwnd(window) {
            cx.spawn(async move |_| {
                PlatformWindow::force_foreground(hwnd);
            })
            .detach();
        }
    }

    fn apply_window_corner_preference(
        &self,
        window: &Window,
        style: WindowCornerPreference,
        _cx: &App,
    ) -> bool {
        let Some(hwnd) = PlatformWindow::extract_hwnd(window) else {
            return false;
        };
        let style = match style {
            WindowCornerPreference::Default => WindowCornerStyle::Default,
            WindowCornerPreference::Round => WindowCornerStyle::Round,
            WindowCornerPreference::RoundSmall => WindowCornerStyle::RoundSmall,
            WindowCornerPreference::DoNotRound => WindowCornerStyle::DoNotRound,
        };
        PlatformWindow::set_window_corner_style(hwnd, style)
    }

    fn display_id_for_rect(&self, rect: &WindowAnchorRect, cx: &App) -> Option<DisplayId> {
        let effective_dpi = if rect.dpi == 0 { 96 } else { rect.dpi };
        let phys = PhysRect {
            x: dp_to_px(rect.x, effective_dpi),
            y: dp_to_px(rect.y, effective_dpi),
            w: dp_to_px(rect.w, effective_dpi).max(1),
            h: dp_to_px(rect.h, effective_dpi).max(1),
        };
        find_display_for_phys_rect(phys, effective_dpi, cx)
    }

    fn cursor_popup_placement(
        &self,
        width_dp: f32,
        height_dp: f32,
        cx: &App,
    ) -> Option<PopupWindowPlacement> {
        let cursor = PlatformWindow::cursor_position_phys();
        let (work, dpi) = if let Some((cx_pos, cy_pos)) = cursor {
            PlatformWindow::monitor_work_area_and_dpi_for_point(cx_pos, cy_pos)
        } else {
            PlatformWindow::monitor_work_area_and_dpi_for_cursor()
        };
        if work.w <= 0 || work.h <= 0 {
            return None;
        }
        let effective_dpi = if dpi == 0 { 96 } else { dpi };
        let target_phys =
            compute_cursor_popup_rect(cursor, work, effective_dpi, width_dp, height_dp);
        let logical_bounds = physical_to_logical_bounds(target_phys, effective_dpi);
        let display_id = find_display_for_phys_rect(target_phys, effective_dpi, cx);
        Some(PopupWindowPlacement {
            logical_bounds,
            display_id,
            physical_bounds: ScreenRect {
                x: target_phys.x,
                y: target_phys.y,
                width: target_phys.w.max(1) as u32,
                height: target_phys.h.max(1) as u32,
            },
        })
    }

    fn place_and_focus_window(
        &self,
        window: &Window,
        physical_bounds: ScreenRect,
        ensure_topmost: bool,
        cx: &mut App,
    ) {
        if let Some(hwnd) = PlatformWindow::extract_hwnd(window) {
            let rect = PhysRect {
                x: physical_bounds.x,
                y: physical_bounds.y,
                w: physical_bounds.width.clamp(1, i32::MAX as u32) as i32,
                h: physical_bounds.height.clamp(1, i32::MAX as u32) as i32,
            };
            cx.spawn(async move |_| {
                let _ = PlatformWindow::set_window_bounds_phys_exact(hwnd, rect, ensure_topmost);
                let _ = PlatformWindow::force_foreground(hwnd);
            })
            .detach();
        }
    }

    fn hide_for_desktop_capture(
        &self,
        cx: &mut App,
    ) -> gpui_kit::Task<nianova_ext_sdk::Result<RestoreCaptureWindows>> {
        cx.spawn(async move |cx| {
            let windows: Vec<_> = cx.update(|cx| {
                let windows = cx
                    .windows()
                    .into_iter()
                    .filter_map(|handle| capture_hwnd(handle, cx).map(|hwnd| (handle, hwnd)))
                    .collect();
                set_desktop_capture_window_hiding(cx, true);
                windows
            });
            // Prefer WDA_EXCLUDEFROMCAPTURE so visible Nianova windows stay steady on screen
            // without flashing, falling back to ShowWindow(SW_HIDE) on older OS builds.
            let suppressed = suppress_visible_windows_for_capture(
                windows,
                |(_, hwnd)| PlatformWindow::is_window_visible(hwnd),
                |(_, hwnd)| PlatformWindow::set_window_excluded_from_capture(hwnd, true),
                |(_, hwnd)| {
                    let _ = PlatformWindow::set_window_excluded_from_capture(hwnd, false);
                },
                |(_, hwnd)| PlatformWindow::hide_window(hwnd),
                |(_, hwnd)| {
                    PlatformWindow::show_window_without_activation(hwnd);
                },
            );
            // Windows defers its activation observers to the same foreground executor.
            // Drain those events before restoring ordinary blur behavior.
            cx.foreground_executor().spawn(async {}).await;
            cx.update(|cx| {
                set_desktop_capture_window_hiding(cx, false);
            });
            let suppressed = suppressed?;
            let restore: RestoreCaptureWindows = Box::new(move |cx| {
                cx.spawn(async move |cx| {
                    let still_open: Vec<_> = cx.update(|cx| {
                        suppressed
                            .into_iter()
                            .filter_map(|item| match item {
                                CaptureWindowSuppression::ExcludedFromCapture((handle, hwnd)) => {
                                    (capture_hwnd(handle, cx) == Some(hwnd)).then_some(
                                        CaptureWindowSuppression::ExcludedFromCapture(hwnd),
                                    )
                                }
                                CaptureWindowSuppression::Hidden((handle, hwnd)) => {
                                    (capture_hwnd(handle, cx) == Some(hwnd))
                                        .then_some(CaptureWindowSuppression::Hidden(hwnd))
                                }
                            })
                            .collect()
                    });
                    restore_suppressed_capture_windows(
                        still_open,
                        |_| true,
                        |hwnd| {
                            let _ = PlatformWindow::set_window_excluded_from_capture(hwnd, false);
                        },
                        |hwnd| !PlatformWindow::is_window_visible(*hwnd),
                        |hwnd| {
                            PlatformWindow::show_window_without_activation(hwnd);
                        },
                    );
                })
            });
            Ok(restore)
        })
    }

    fn capture_display_id(&self, monitor: ScreenMonitor, cx: &App) -> Option<DisplayId> {
        cx.displays()
            .iter()
            .map(|display| display.id())
            .find(|id| u64::from(*id) == monitor.id)
    }

    fn show_capture_surface(
        &self,
        window: AnyWindowHandle,
        monitor: ScreenMonitor,
        focus: bool,
        cx: &mut App,
    ) -> gpui_kit::Task<nianova_ext_sdk::Result<()>> {
        show_capture_window(window, monitor, "overlay", None, focus, cx)
    }

    fn show_long_capture_surface(
        &self,
        window: AnyWindowHandle,
        monitor: ScreenMonitor,
        capture_region: Option<ScreenRect>,
        cx: &mut App,
    ) -> gpui_kit::Task<nianova_ext_sdk::Result<()>> {
        let role = if capture_region.is_some() {
            "control"
        } else {
            "result"
        };
        show_capture_window(
            window,
            monitor,
            role,
            capture_region,
            capture_region.is_none(),
            cx,
        )
    }

    fn hide_capture_overlays(
        &self,
        windows: Vec<AnyWindowHandle>,
        control: AnyWindowHandle,
        cx: &mut App,
    ) -> gpui_kit::Task<nianova_ext_sdk::Result<RestoreCaptureWindows>> {
        cx.spawn(async move |cx| {
            let overlays = cx
                .update(|cx| {
                    windows
                        .into_iter()
                        .map(|handle| {
                            handle
                                .update(cx, |_, window, _| {
                                    PlatformWindow::extract_hwnd(window)
                                        .map(|hwnd| (handle, hwnd, window.is_window_active()))
                                })
                                .ok()
                                .flatten()
                        })
                        .collect::<Option<Vec<_>>>()
                })
                .filter(|overlays| !overlays.is_empty())
                .ok_or_else(|| NianovaError::Platform("截图遮罩已关闭".into()))?;
            let control = cx
                .update(|cx| capture_hwnd(control, cx))
                .ok_or_else(|| NianovaError::Platform("长截图控制栏已关闭".into()))?;
            let mut hidden = Vec::new();
            for (handle, hwnd, active) in overlays {
                if !PlatformWindow::is_window_visible(hwnd) {
                    continue;
                }
                PlatformWindow::hide_window(hwnd);
                if PlatformWindow::is_window_visible(hwnd) {
                    let native_error = PlatformWindow::last_window_error();
                    tracing::warn!(
                        role = "overlay",
                        step = "hide",
                        native_error,
                        "capture surface setup failed"
                    );
                    restore_capture_overlays(&hidden);
                    return Err(NianovaError::Platform("无法暂隐当前截图遮罩".into()));
                }
                hidden.push((handle, hwnd, active));
            }
            // Esc remains available while the original selection is hidden.
            if !PlatformWindow::force_foreground(control) {
                tracing::warn!(
                    role = "control",
                    step = "focus during handoff",
                    native_error = PlatformWindow::last_window_error(),
                    "capture control focus failed"
                );
            }
            let restore: RestoreCaptureWindows = Box::new(move |cx| {
                cx.spawn(async move |cx| {
                    let hidden = cx.update(|cx| {
                        hidden
                            .into_iter()
                            .filter(|(handle, hwnd, _)| capture_hwnd(*handle, cx) == Some(*hwnd))
                            .collect::<Vec<_>>()
                    });
                    restore_capture_overlays(&hidden);
                })
            });
            Ok(restore)
        })
    }

    fn show_capture_border(
        &self,
        monitor: ScreenMonitor,
        region: ScreenRect,
    ) -> nianova_ext_sdk::Result<Option<CaptureBorder>> {
        match NativeCaptureBorder::open(monitor, region) {
            Ok(border) => Ok(border.map(|border| {
                let hwnd = border.hwnd();
                let set_error = try_capture_exclusion(hwnd);
                // The platform verified the outer rectangle and transferred a clipped ring to Win32.
                verify_capture_exclusion(hwnd, "border", monitor, set_error, true);
                CaptureBorder::new(move || drop(border))
            })),
            Err(error) => {
                tracing::warn!(
                    role = "border", monitor_id = monitor.id, dpi = monitor.dpi,
                    expected = ?region, %error, "capture border setup failed"
                );
                Err(error)
            }
        }
    }
}

fn restore_capture_overlays(hidden: &[(AnyWindowHandle, isize, bool)]) {
    for &(_, hwnd, _) in hidden {
        if !PlatformWindow::show_window_without_activation(hwnd) {
            tracing::warn!(
                role = "overlay",
                step = "restore",
                native_error = PlatformWindow::last_window_error(),
                "capture overlay restore failed"
            );
        }
    }
    if let Some((_, hwnd, _)) = hidden.iter().find(|(_, _, active)| *active) {
        PlatformWindow::force_foreground(*hwnd);
    }
}

/// Returns `true` when all Nianova windows have stayed hidden long enough to release memory.
pub(crate) fn should_release_idle_memory(
    all_hidden_elapsed: Option<Duration>,
    configured_secs: Option<u32>,
    smoke_mode: bool,
) -> bool {
    if smoke_mode {
        return false;
    }
    match (all_hidden_elapsed, configured_secs) {
        (Some(elapsed), Some(secs)) => elapsed >= Duration::from_secs(u64::from(secs)),
        _ => false,
    }
}

struct UiControllerInner {
    // Each task awaits its predecessor, preserving the order of user edits across windows.
    index_update: Option<gpui_kit::Task<()>>,
    launcher: LauncherCatalog,
    file_action: Option<gpui_kit::Task<()>>,
    search_window: Option<(AnyWindowHandle, Entity<SearchView>)>,
    search_opening: bool,
    search_visible: bool,
    index_ui_active: bool,
    pending_force_mode: Option<SearchMode>,
    settings_window: Option<(AnyWindowHandle, Entity<SettingsView>)>,
    settings_opening: bool,
    tray_popover: Option<(AnyWindowHandle, Entity<TrayPopoverView>)>,
    tray_opening: bool,
    last_popover_blur: Option<Instant>,
    registered_os_hotkeys: HashMap<u32, HotkeySpec>,
    os_hotkey_errors: BTreeMap<String, String>,
    hotkey_capture_active: bool,
    smoke_mode: bool,
    idle_release_gen: u64,
    all_hidden_since: Option<Instant>,
    last_applied_service_connected: bool,
    last_applied_bound_roots: Option<Vec<BoundRoot>>,
    scope_sync_gen: u64,
    _core_event_sub: Option<CoreEventSubscription>,
    _window_closed_sub: Option<gpui_kit::Subscription>,
}

/// Unsubscribes the event-bus listener when the owning controller is dropped.
struct CoreEventSubscription {
    events: EventBus,
    id: SubscriptionId,
}

impl Drop for CoreEventSubscription {
    fn drop(&mut self) {
        self.events.unsubscribe(self.id);
    }
}

/// Ensures the GPU graphics session is attached before creating a window.
///
/// Cold start and idle memory release run with `WindowingRequest::Headless` so
/// `VSyncProvider` does not spin while no window is open. On Windows `attach_gpu`
/// runs synchronously inside `request_windowing`, returning a ready task.
fn ensure_windowed(cx: &mut App) -> bool {
    #[cfg(test)]
    {
        let _ = cx;
        true
    }
    #[cfg(not(test))]
    {
        if cx.graphical_environment().is_some() {
            return true;
        }
        let t0 = Instant::now();
        let environment = gpui_kit::GraphicalEnvironment::detect();
        let detected_at = Instant::now();
        let task = cx.request_windowing(gpui_kit::WindowingRequest::Windowed(environment));
        tracing::debug!(
            detect_ms = detected_at.duration_since(t0).as_millis() as u64,
            request_ms = detected_at.elapsed().as_millis() as u64,
            "GPUI cold windowing request returned"
        );
        cx.spawn(async move |_| {
            if let Err(err) = task.await {
                tracing::error!(%err, "failed to attach GPUI graphics session");
            }
        })
        .detach();
        let attached = cx.graphical_environment().is_some();
        if attached {
            let attach_ms = t0.elapsed().as_secs_f64() * 1000.0;
            tracing::debug!(
                attach_ms = format_args!("{attach_ms:.2}"),
                "GPUI graphics session attached"
            );
        }
        attached
    }
}

/// Single-threaded GPUI coordinator owning window handles and high-level UI actions.
#[derive(Clone)]
pub struct UiController {
    services: Rc<AppServices>,
    inner: Rc<RefCell<UiControllerInner>>,
}

impl UiController {
    /// Creates a new UI controller backed by `services`.
    pub fn new(services: Rc<AppServices>, smoke_mode: bool) -> Self {
        Self {
            services,
            inner: Rc::new(RefCell::new(UiControllerInner {
                index_update: None,
                launcher: LauncherCatalog::default(),
                file_action: None,
                search_window: None,
                search_opening: false,
                search_visible: false,
                index_ui_active: false,
                pending_force_mode: None,
                settings_window: None,
                settings_opening: false,
                tray_popover: None,
                tray_opening: false,
                last_popover_blur: None,
                registered_os_hotkeys: HashMap::new(),
                os_hotkey_errors: BTreeMap::new(),
                hotkey_capture_active: false,
                smoke_mode,
                idle_release_gen: 0,
                all_hidden_since: None,
                last_applied_service_connected: false,
                last_applied_bound_roots: None,
                scope_sync_gen: 0,
                _core_event_sub: None,
                _window_closed_sub: None,
            })),
        }
    }

    /// Returns a reference to the injected application services.
    pub fn services(&self) -> &Rc<AppServices> {
        &self.services
    }

    /// Returns `true` when running inside automated `--smoke-test` mode.
    pub fn smoke_mode(&self) -> bool {
        self.inner.borrow().smoke_mode
    }

    /// Clears the tracked search window handle only if it matches `handle`.
    pub fn clear_search_window_handle(&self, handle: AnyWindowHandle) {
        let removed = {
            let mut inner = self.inner.borrow_mut();
            if inner
                .search_window
                .as_ref()
                .is_some_and(|(current, _)| *current == handle)
            {
                inner.search_window.take()
            } else {
                None
            }
        };
        drop(removed);
        self.sync_index_ui_active();
    }

    /// Updates whether the search window is currently visible and syncs index UI active state.
    pub(crate) fn set_search_window_visible(&self, visible: bool) {
        self.inner.borrow_mut().search_visible = visible;
        if visible {
            self.cancel_idle_memory_release();
        }
        self.sync_index_ui_active();
    }

    /// Registers the global GPUI window-closed observer that drives idle memory release.
    pub fn install_idle_release_observer(&self, cx: &mut App) {
        let controller = self.clone();
        let sub = cx.on_window_closed(move |cx, closed_id| {
            controller.reschedule_idle_memory_release_excluding(Some(closed_id), cx);
        });
        self.inner.borrow_mut()._window_closed_sub = Some(sub);
    }

    /// Subscribes to [`CoreEvent::IndexStatusChanged`] for scope-mode and settings card sync.
    pub fn install_core_event_observer(&self, cx: &mut App) {
        if self.inner.borrow()._core_event_sub.is_some() {
            return;
        }
        let (tx, rx) = async_channel::unbounded::<CoreEvent>();
        let id = self.services.events.subscribe(move |event: &CoreEvent| {
            if matches!(event, CoreEvent::IndexStatusChanged) {
                // Non-blocking bridge from arbitrary publisher threads onto the UI executor.
                let _ = tx.try_send(event.clone());
            }
        });
        self.inner.borrow_mut()._core_event_sub = Some(CoreEventSubscription {
            events: self.services.events.clone(),
            id,
        });

        let controller = self.clone();
        cx.spawn(async move |cx| {
            while rx.recv().await.is_ok() {
                cx.update(|cx| controller.handle_core_event_index_status(cx));
            }
        })
        .detach();

        // Reconcile immediately in case startup already connected to nianova-indexd.
        self.check_service_connection_scope_sync(cx);
    }

    fn handle_core_event_index_status(&self, cx: &mut App) {
        self.check_service_connection_scope_sync(cx);
    }

    /// When `SmartAllLocal` is active and `nianova-indexd` connectivity flips, recompute and apply
    /// preset roots in the background. Repeated events during in-flight sync are coalesced via
    /// `last_applied_service_connected` and `scope_sync_gen` so no event loop can oscillate.
    fn check_service_connection_scope_sync(&self, cx: &mut App) {
        if self.services.settings.read().index_scope_preset != IndexScopePreset::SmartAllLocal {
            return;
        }
        let connected = self.services.index_engine.is_service_connected();
        let (sync_gen, previous) = {
            let mut inner = self.inner.borrow_mut();
            if inner.last_applied_service_connected == connected {
                return;
            }
            // Record intent synchronously before spawning so duplicate events become no-ops.
            inner.last_applied_service_connected = connected;
            inner.scope_sync_gen = inner.scope_sync_gen.wrapping_add(1);
            (inner.scope_sync_gen, inner.index_update.take())
        };

        let services = self.services.clone();
        let controller = self.clone();
        let task = cx.spawn(async move |cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let observed = cx
                .background_executor()
                .spawn(async move { PlatformVolumes.volumes().unwrap_or_default() })
                .await;

            let still_valid = {
                let inner = controller.inner.borrow();
                inner.scope_sync_gen == sync_gen
                    && services.index_engine.is_service_connected() == connected
                    && services.settings.read().index_scope_preset
                        == IndexScopePreset::SmartAllLocal
            };
            if !still_valid {
                return;
            }

            let mut scratch = services.settings.read().clone();
            let bound = effective_bound_roots_for_mode(
                &mut scratch,
                &services.search_locations,
                &observed,
                connected,
            );
            {
                let mut inner = controller.inner.borrow_mut();
                if inner.last_applied_bound_roots.as_ref() == Some(&bound) {
                    return;
                }
                inner.last_applied_bound_roots = Some(bound.clone());
            }

            let engine = services.index_engine.clone();
            cx.background_executor()
                .spawn(async move {
                    engine.apply_bound_roots(bound);
                })
                .await;
            cx.update(|cx| cx.refresh_windows());
        });
        self.inner.borrow_mut().index_update = Some(task);
    }

    /// Cancels any pending idle memory release and resets the all-hidden timestamp.
    pub fn cancel_idle_memory_release(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.idle_release_gen = inner.idle_release_gen.wrapping_add(1);
        inner.all_hidden_since = None;
    }

    /// Reschedules idle memory release when no Nianova window is currently visible.
    pub fn reschedule_idle_memory_release(&self, cx: &mut App) {
        self.reschedule_idle_memory_release_excluding(None, cx);
    }

    fn has_any_visible_window_excluding(
        &self,
        excluded: Option<gpui_kit::WindowId>,
        cx: &App,
    ) -> bool {
        let (search_window_id, search_visible) = {
            let inner = self.inner.borrow();
            (
                inner
                    .search_window
                    .as_ref()
                    .map(|(handle, _)| handle.window_id()),
                inner.search_visible,
            )
        };
        for handle in cx.windows() {
            let window_id = handle.window_id();
            if excluded == Some(window_id) {
                continue;
            }
            if search_window_id == Some(window_id) {
                if search_visible {
                    return true;
                }
                continue;
            }
            return true;
        }
        false
    }

    fn reschedule_idle_memory_release_excluding(
        &self,
        excluded: Option<gpui_kit::WindowId>,
        cx: &mut App,
    ) {
        if self.smoke_mode() {
            self.cancel_idle_memory_release();
            return;
        }
        if self.has_any_visible_window_excluding(excluded, cx) {
            self.cancel_idle_memory_release();
            return;
        }

        let (my_gen, hidden_since) = {
            let mut inner = self.inner.borrow_mut();
            inner.idle_release_gen = inner.idle_release_gen.wrapping_add(1);
            if inner.all_hidden_since.is_none() {
                inner.all_hidden_since = Some(Instant::now());
            }
            (inner.idle_release_gen, inner.all_hidden_since)
        };
        let configured = self.services.settings.read().search_auto_clear_secs;
        let Some(secs) = configured else {
            return;
        };
        let Some(hidden_since) = hidden_since else {
            return;
        };
        let remaining = Duration::from_secs(u64::from(secs)).saturating_sub(hidden_since.elapsed());
        // Give GPUI/DXGI 500ms to release swap-chain resources after a window closes.
        let remaining = if excluded.is_some() {
            remaining.max(Duration::from_millis(500))
        } else {
            remaining
        };
        let controller = self.clone();
        cx.spawn(async move |cx| {
            if !remaining.is_zero() {
                cx.background_executor().timer(remaining).await;
            } else {
                // Yield to the next event-loop tick so window removal and RefCell borrows settle.
                cx.foreground_executor().spawn(async {}).await;
            }

            let outcome = cx.update(|cx| {
                let gate_ok = {
                    let inner = controller.inner.borrow();
                    inner.idle_release_gen == my_gen
                        && should_release_idle_memory(
                            inner.all_hidden_since.map(|t| t.elapsed()),
                            controller.services.settings.read().search_auto_clear_secs,
                            inner.smoke_mode,
                        )
                };
                if !gate_ok || controller.has_any_visible_window_excluding(None, cx) {
                    return None;
                }
                let existing = controller.inner.borrow().search_window.clone();
                let Some((win_handle, view)) = existing else {
                    return Some(false);
                };
                Some(
                    win_handle
                        .update(cx, |_, window, cx| {
                            view.update(cx, |this, cx| this.destroy_for_idle_release(window, cx))
                        })
                        .unwrap_or(false),
                )
            });

            let Some(destroyed_search) = outcome else {
                return;
            };
            if destroyed_search {
                // Allow GPUI/DXGI a moment to finish tearing down the window frame.
                // `on_window_closed` usually bumps `idle_release_gen` and takes over.
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
            }
            let release_ready = cx.update(|cx| {
                let gate_ok = {
                    let inner = controller.inner.borrow();
                    inner.idle_release_gen == my_gen
                        && !inner.smoke_mode
                        && controller
                            .services
                            .settings
                            .read()
                            .search_auto_clear_secs
                            .is_some()
                };
                gate_ok
                    && !controller.is_search_window_visible()
                    && !controller.has_any_visible_window_excluding(None, cx)
                    && cx.windows().is_empty()
            });
            if !release_ready {
                return;
            }

            if cx.update(|cx| cx.graphical_environment().is_some()) {
                let detach_task =
                    cx.update(|cx| cx.request_windowing(gpui_kit::WindowingRequest::Headless));
                if let Err(err) = detach_task.await {
                    tracing::error!(%err, "failed to detach GPUI graphics session");
                }
                // Let VSyncProvider finish its last vblank and drop its device references.
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let still_headless_idle = cx.update(|cx| {
                    let gate_ok = {
                        let inner = controller.inner.borrow();
                        inner.idle_release_gen == my_gen
                            && !inner.smoke_mode
                            && controller
                                .services
                                .settings
                                .read()
                                .search_auto_clear_secs
                                .is_some()
                    };
                    gate_ok && cx.windows().is_empty() && cx.graphical_environment().is_none()
                });
                if !still_headless_idle {
                    return;
                }
            }
            let index_engine = controller.services.index_engine.clone();
            cx.background_executor()
                .spawn(async move {
                    // Unmaps read-only v5 mmap base, drops FileLookup & refinement caches.
                    index_engine.release_idle_memory();
                })
                .await;
            nianova_platform::trim_current_process_working_set();
        })
        .detach();
    }

    /// Returns the last known search-window visibility tracked by the controller.
    pub(crate) fn is_search_window_visible(&self) -> bool {
        self.inner.borrow().search_visible
    }

    /// Syncs `HybridIndexEngine::set_ui_active` when search visibility or settings openness changes.
    pub(crate) fn sync_index_ui_active(&self) {
        let active = {
            let mut inner = self.inner.borrow_mut();
            let active = inner.search_visible || inner.settings_window.is_some();
            if inner.index_ui_active == active {
                return;
            }
            inner.index_ui_active = active;
            active
        };
        self.services.index_engine.set_ui_active(active);
    }

    pub fn refresh_launcher_apps(&self, cx: &mut App) {
        if self.smoke_mode() {
            return;
        }
        let generation = {
            let mut inner = self.inner.borrow_mut();
            let catalog = &mut inner.launcher;
            if catalog.running
                || catalog
                    .last_refresh
                    .is_some_and(|when| when.elapsed() < Duration::from_secs(60))
            {
                return;
            }
            catalog.running = true;
            catalog.generation
        };
        let controller = self.clone();
        let services = self.services.clone();
        let scope = resolve_search_scope(&services.settings.read(), &services.search_locations);
        let ops = services.file_ops.clone();
        let storage = services.storage.clone();
        let settings = services.settings.read().clone();
        cx.spawn(async move |cx| {
            let apps = cx
                .background_executor()
                .spawn(async move {
                    let config = effective_exclusions(
                        storage.as_ref(),
                        load_exclusion_config(storage.as_ref(), &settings),
                    );
                    let Ok(matcher) = ExclusionMatcher::compile(&config) else {
                        return None;
                    };
                    Some(discover_catalog(ops.as_ref(), &scope.apps, &matcher))
                })
                .await;
            let changed = {
                let mut inner = controller.inner.borrow_mut();
                let Some(apps) = apps else {
                    if generation == inner.launcher.generation {
                        inner.launcher.running = false;
                    }
                    return;
                };
                if inner.launcher.replace(generation, apps) {
                    inner.launcher.publish(&services.index_engine);
                    true
                } else {
                    false
                }
            };
            if changed {
                services.events.publish(&CoreEvent::IndexStatusChanged);
            }
        })
        .detach();
    }

    pub(crate) fn launch_search_app(&self, key: &str, cx: &mut App) -> Result<()> {
        let (aumid, name) = {
            let inner = self.inner.borrow();
            inner
                .launcher
                .apps
                .iter()
                .find_map(|app| match &app.target {
                    nianova_platform::DiscoveredAppTarget::Shell {
                        aumid,
                        display_name,
                    } if nianova_index::LauncherApp::shell_key(aumid) == key => {
                        Some((aumid.clone(), display_name.clone()))
                    }
                    _ => None,
                })
                .ok_or_else(|| anyhow!("该应用已不可用"))?
        };
        let file_ops = self.services.file_ops.clone();
        let storage = self.services.storage.clone();
        let mru_cache = self.services.mru_cache.clone();
        let controller = self.clone();
        let key = key.to_owned();
        cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    launch_and_record(
                        || file_ops.launch_shell_app(&aumid),
                        || {
                            if storage
                                .db()
                                .record_mru_with_volume(
                                    &key,
                                    &name,
                                    nianova_ext_sdk::FileCategory::App.label(),
                                    None,
                                    &key,
                                )
                                .is_ok()
                            {
                                mru_cache.invalidate();
                            }
                        },
                    )
                })
                .await;
            cx.update(|cx| match result {
                Ok(()) => controller.hide_search("open_item", cx),
                Err(err) => tracing::warn!(%err, "failed to launch Windows app"),
            });
        })
        .detach();
        Ok(())
    }

    pub(crate) fn shell_app_menu_info(&self, key: &str) -> Option<ShellAppMenuInfo> {
        let inner = self.inner.borrow();
        inner
            .launcher
            .apps
            .iter()
            .find_map(|app| match &app.target {
                nianova_platform::DiscoveredAppTarget::Shell { aumid, .. }
                    if nianova_index::LauncherApp::shell_key(aumid) == key =>
                {
                    let target_path = app.launch_target.as_ref().map(|target| target.path.clone());
                    let install_dir = (!app.root.as_os_str().is_empty()).then(|| app.root.clone());
                    Some(ShellAppMenuInfo {
                        aumid: aumid.clone(),
                        target_path,
                        install_dir,
                    })
                }
                _ => None,
            })
    }

    pub(crate) fn execute_shell_app_action(
        &self,
        action: &str,
        key: &str,
        cx: &mut App,
    ) -> Result<()> {
        match action {
            SHELL_APP_ACTION_OPEN => self.launch_search_app(key, cx),
            SHELL_APP_ACTION_RUN_AS_ADMIN => {
                let path = self
                    .shell_app_menu_info(key)
                    .and_then(|info| info.target_path)
                    .filter(|path| {
                        path.extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                    })
                    .ok_or_else(|| anyhow!("该应用没有可提权运行的可执行文件"))?;
                let file_ops = self.services.file_ops.clone();
                let controller = self.clone();
                cx.spawn(async move |cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { file_ops.open_path_as_admin(&path) })
                        .await;
                    cx.update(|cx| match result {
                        Ok(()) => controller.hide_search("open_item", cx),
                        Err(err) => {
                            tracing::warn!(%err, "failed to run Windows app as admin");
                            controller.set_search_status(format!("管理员运行失败：{err}"), cx);
                        }
                    });
                })
                .detach();
                Ok(())
            }
            SHELL_APP_ACTION_REVEAL => {
                let info = self
                    .shell_app_menu_info(key)
                    .ok_or_else(|| anyhow!("该应用已不可用"))?;
                let reveal_target = match info.target_path {
                    Some(target) => ShellRevealTarget::Reveal(target),
                    None => info
                        .install_dir
                        .filter(|dir| dir.is_dir())
                        .map(ShellRevealTarget::OpenDir)
                        .ok_or_else(|| anyhow!("该应用没有可打开的安装位置"))?,
                };
                let file_ops = self.services.file_ops.clone();
                let controller = self.clone();
                cx.spawn(async move |cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            match reveal_target {
                                ShellRevealTarget::Reveal(path) => {
                                    file_ops.reveal_in_explorer(&path)
                                }
                                ShellRevealTarget::OpenDir(dir) => file_ops.open_path(&dir),
                            }
                        })
                        .await;
                    if let Err(err) = result {
                        tracing::warn!(%err, "failed to open shell app location");
                        cx.update(|cx| {
                            controller.set_search_status(format!("打开所在位置失败：{err}"), cx)
                        });
                    }
                })
                .detach();
                Ok(())
            }
            SHELL_APP_ACTION_COPY_PATH => {
                let path = self
                    .shell_app_menu_info(key)
                    .and_then(|info| info.target_path)
                    .ok_or_else(|| anyhow!("该应用没有可复制的路径"))?;
                cx.write_to_clipboard(ClipboardItem::new_string(
                    path.to_string_lossy().into_owned(),
                ));
                Ok(())
            }
            SHELL_APP_ACTION_COPY_AUMID => {
                let aumid = self
                    .shell_app_menu_info(key)
                    .map(|info| info.aumid)
                    .or_else(|| key.strip_prefix("shell-app:").map(str::to_owned))
                    .filter(|aumid| !aumid.is_empty())
                    .ok_or_else(|| anyhow!("该应用已不可用"))?;
                cx.write_to_clipboard(ClipboardItem::new_string(aumid));
                Ok(())
            }
            _ => Err(anyhow!("未知的应用右键操作")),
        }
    }

    /// Opens the search window if absent, shows it if hidden, or toggles/switches its mode.
    pub fn open_or_toggle_search(
        &self,
        toggle_if_visible: bool,
        force_mode: Option<SearchMode>,
        cx: &mut App,
    ) {
        self.cancel_idle_memory_release();
        self.refresh_launcher_apps(cx);
        let existing = self.inner.borrow().search_window.clone();
        if let Some((win_handle, view)) = existing {
            let updated = win_handle.update(cx, |_, window, cx| {
                view.update(cx, |this, cx| {
                    if !this.is_visible() {
                        this.show(force_mode, window, cx);
                    } else if let Some(mode) = force_mode {
                        this.animate_to_mode(mode, window, cx);
                    } else if toggle_if_visible {
                        this.toggle_mode(window, cx);
                    }
                });
            });
            if updated.is_ok() {
                let visible = view.read(cx).is_visible();
                self.set_search_window_visible(visible);
                return;
            }
            {
                let mut inner = self.inner.borrow_mut();
                inner.search_window = None;
                inner.search_visible = false;
            }
            self.sync_index_ui_active();
        }

        if !ensure_windowed(cx) {
            tracing::error!("cannot open SearchWindow: GPUI graphics session unavailable");
            return;
        }

        {
            let mut inner = self.inner.borrow_mut();
            if inner.search_opening {
                if let Some(mode) = force_mode {
                    inner.pending_force_mode = Some(mode);
                }
                return;
            }
            inner.search_opening = true;
            inner.pending_force_mode = None;
        }

        let t0 = Instant::now();
        let allow_blur_hide = !self.smoke_mode();
        let initial_mode = force_mode.unwrap_or(SearchMode::Quick);
        let (work, dpi) = PlatformWindow::monitor_work_area_and_dpi_for_cursor();
        let (quick, full) = compute_search_rects(work, dpi);
        let initial_target = match initial_mode {
            SearchMode::Quick => quick,
            SearchMode::Full => full,
        };
        let logical_bounds = physical_to_logical_bounds(initial_target, dpi);

        let options = WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            focus: true,
            show: true,
            display_id: find_display_for_phys_rect(initial_target, dpi, cx),
            window_background: WindowBackgroundAppearance::Opaque,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_bounds: Some(WindowBounds::Windowed(logical_bounds)),
            ..Default::default()
        };

        let controller = self.clone();
        cx.spawn(async move |cx| {
            let task = cx.update(|cx| {
                let ctrl_for_view = controller.clone();
                open_window(options, cx, move |window, cx| {
                    cx.new(|cx| {
                        SearchView::new(
                            ctrl_for_view,
                            initial_mode,
                            initial_target,
                            window,
                            cx,
                            allow_blur_hide,
                        )
                    })
                })
            });
            let opened = task.await;
            let Ok((win_handle, view)) = opened else {
                let mut inner = controller.inner.borrow_mut();
                inner.search_opening = false;
                inner.pending_force_mode = None;
                tracing::error!("failed to open SearchWindow");
                return;
            };
            let final_mode = {
                let mut inner = controller.inner.borrow_mut();
                inner.search_opening = false;
                inner.search_window = Some((win_handle, view.clone()));
                inner.search_visible = true;
                inner.pending_force_mode.take()
            };
            controller.cancel_idle_memory_release();
            controller.sync_index_ui_active();
            let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
            tracing::info!(
                cold_ms = format_args!("{cold_ms:.2}"),
                dpi,
                ?initial_mode,
                target = ?initial_target,
                "SearchWindow cold open completed"
            );
            if let Some(mode) = final_mode
                && mode != initial_mode
            {
                cx.update(|cx| {
                    let _ = win_handle.update(cx, |_, window, cx| {
                        view.update(cx, |this, cx| this.animate_to_mode(mode, window, cx));
                    });
                });
            }
        })
        .detach();
    }

    /// Hides the warm search window without destroying it.
    pub fn hide_search(&self, reason: &str, cx: &mut App) {
        let existing = self.inner.borrow().search_window.clone();
        if let Some((win_handle, view)) = existing {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| {
                    this.hide(reason, cx);
                    cx.notify();
                });
            });
        }
    }

    /// Opens the settings window (or focuses the existing one) on `tab`.
    pub fn open_settings(&self, tab: SettingsTab, cx: &mut App) {
        self.cancel_idle_memory_release();
        let existing = self.inner.borrow().settings_window.clone();
        if let Some((win_handle, view)) = existing {
            let mut hwnd_to_focus = None;
            let updated = win_handle.update(cx, |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.set_tab(tab, cx);
                });
                hwnd_to_focus = PlatformWindow::extract_hwnd(window);
            });
            if updated.is_ok() {
                self.sync_index_ui_active();
                if let Some(hwnd) = hwnd_to_focus {
                    cx.spawn(async move |_| {
                        PlatformWindow::force_foreground(hwnd);
                    })
                    .detach();
                }
                return;
            }
            self.clear_settings_handle();
        }

        if !ensure_windowed(cx) {
            tracing::error!("cannot open SettingsWindow: GPUI graphics session unavailable");
            return;
        }

        {
            let mut inner = self.inner.borrow_mut();
            if inner.settings_opening {
                return;
            }
            inner.settings_opening = true;
        }

        let (work, dpi) = PlatformWindow::monitor_work_area_and_dpi_for_cursor();
        let w =
            ((SETTINGS_WIDTH_DP * dpi as f32 / 96.0).round() as i32).min((work.w - 48).max(320));
        let h =
            ((SETTINGS_HEIGHT_DP * dpi as f32 / 96.0).round() as i32).min((work.h - 48).max(240));
        let target = PhysRect {
            x: work.x + (work.w - w) / 2,
            y: work.y + (work.h - h) / 2,
            w,
            h,
        };
        let logical_bounds = physical_to_logical_bounds(target, dpi);
        let min_w = SETTINGS_MIN_WIDTH_DP.min(f32::from(logical_bounds.size.width));
        let min_h = SETTINGS_MIN_HEIGHT_DP.min(f32::from(logical_bounds.size.height));

        let options = WindowOptions {
            kind: WindowKind::Normal,
            titlebar: Some(TitlebarOptions {
                title: Some("Nianova · 设置".into()),
                ..Default::default()
            }),
            focus: true,
            show: true,
            display_id: find_display_for_phys_rect(target, dpi, cx),
            window_background: WindowBackgroundAppearance::Opaque,
            is_movable: true,
            is_resizable: true,
            is_minimizable: true,
            window_bounds: Some(WindowBounds::Windowed(logical_bounds)),
            window_min_size: Some(size(px(min_w), px(min_h))),
            ..Default::default()
        };

        let controller = self.clone();
        cx.spawn(async move |cx| {
            let task = cx.update(|cx| {
                let ctrl_for_view = controller.clone();
                open_window(options, cx, move |window, cx| {
                    let close_controller = ctrl_for_view.clone();
                    window.on_window_should_close(cx, move |_, _| {
                        close_controller.clear_settings_handle();
                        true
                    });
                    cx.new(|cx| {
                        let view = SettingsView::new(ctrl_for_view, tab, target, window, cx);
                        for source in view.plugin_icon_cache.values().flatten() {
                            crate::assets::claim_image(source, cx);
                        }
                        cx.on_release(|view, cx| {
                            for source in view.plugin_icon_cache.values().flatten() {
                                crate::assets::release_image(source, cx);
                            }
                        })
                        .detach();
                        view
                    })
                })
            });
            let opened = task.await;
            let Ok((win_handle, view)) = opened else {
                controller.inner.borrow_mut().settings_opening = false;
                tracing::error!("failed to open SettingsWindow");
                return;
            };
            let mut inner = controller.inner.borrow_mut();
            inner.settings_opening = false;
            inner.settings_window = Some((win_handle, view));
            drop(inner);
            controller.cancel_idle_memory_release();
            controller.sync_index_ui_active();
            tracing::info!(?tab, dpi, "SettingsWindow opened");
        })
        .detach();
    }

    /// Closes the settings window if it is currently open.
    pub fn close_settings(&self, cx: &mut App) {
        let failures = self.end_hotkey_capture();
        if !failures.is_empty() {
            self.set_search_status(HOTKEY_OCCUPIED_STATUS_MSG.to_owned(), cx);
        }
        let existing = self.inner.borrow_mut().settings_window.take();
        self.sync_index_ui_active();
        if let Some((win_handle, view)) = existing {
            let closed_id = win_handle.window_id();
            let _ = win_handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            drop(view);
            self.reschedule_idle_memory_release_excluding(Some(closed_id), cx);
        }
    }

    /// Clears the tracked settings window handle after the window closes itself.
    pub(crate) fn clear_settings_handle(&self) {
        self.end_hotkey_capture();
        let removed = self.inner.borrow_mut().settings_window.take();
        drop(removed);
        self.sync_index_ui_active();
    }

    /// Toggles the frameless tray popover anchored near `icon_rect` with 150ms blur debounce.
    pub fn toggle_tray_popover(&self, icon_rect: Option<PhysRect>, cx: &mut App) {
        let existing = self.inner.borrow().tray_popover.clone();
        if let Some((win_handle, _)) = existing {
            let closed_id = win_handle.window_id();
            let closed = win_handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            self.inner.borrow_mut().tray_popover = None;
            if closed.is_ok() {
                self.reschedule_idle_memory_release_excluding(Some(closed_id), cx);
                tracing::debug!("TrayPopover toggled closed");
                return;
            }
        }

        if let Some(blurred_at) = self.inner.borrow().last_popover_blur
            && blurred_at.elapsed() < TRAY_BLUR_DEBOUNCE
        {
            tracing::debug!(
                elapsed_ms = blurred_at.elapsed().as_secs_f64() * 1000.0,
                "TrayClick ignored by 150ms blur debounce"
            );
            return;
        }

        if !ensure_windowed(cx) {
            tracing::error!("cannot open TrayPopover: GPUI graphics session unavailable");
            return;
        }

        {
            let mut inner = self.inner.borrow_mut();
            if inner.tray_opening {
                return;
            }
            inner.tray_opening = true;
        }
        self.cancel_idle_memory_release();

        let allow_blur_close = !self.smoke_mode();
        let (work, dpi) = if let Some(icon) = icon_rect.filter(|r| r.w > 0 && r.h > 0) {
            PlatformWindow::monitor_work_area_and_dpi_for_point(
                icon.x + icon.w / 2,
                icon.y + icon.h / 2,
            )
        } else {
            PlatformWindow::monitor_work_area_and_dpi_for_point(0, 0)
        };
        let official_count = self
            .services
            .ext_manager
            .read()
            .official_tray_entries()
            .len();
        let popover_h = compute_tray_popover_height(official_count);
        let target_phys =
            compute_tray_popover_rect(icon_rect, work, dpi, POPOVER_WIDTH_DP, popover_h);
        let logical_bounds = physical_to_logical_bounds(target_phys, dpi);

        let options = WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            focus: true,
            show: true,
            display_id: find_display_for_phys_rect(target_phys, dpi, cx),
            window_background: WindowBackgroundAppearance::Opaque,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_bounds: Some(WindowBounds::Windowed(logical_bounds)),
            ..Default::default()
        };

        let controller = self.clone();
        cx.spawn(async move |cx| {
            let task = cx.update(|cx| {
                let ctrl_for_view = controller.clone();
                open_window(options, cx, move |window, cx| {
                    cx.new(|cx| {
                        TrayPopoverView::new(
                            ctrl_for_view,
                            icon_rect,
                            target_phys,
                            allow_blur_close,
                            window,
                            cx,
                        )
                    })
                })
            });
            let opened = task.await;
            let Ok((win_handle, view)) = opened else {
                controller.inner.borrow_mut().tray_opening = false;
                tracing::error!("failed to open TrayPopover");
                return;
            };
            let mut inner = controller.inner.borrow_mut();
            inner.tray_opening = false;
            inner.tray_popover = Some((win_handle, view));
            drop(inner);
            controller.cancel_idle_memory_release();
        })
        .detach();
    }

    /// Closes the tray popover if it is currently open.
    pub fn close_tray_popover(&self, cx: &mut App) {
        let existing = self.inner.borrow_mut().tray_popover.take();
        if let Some((win_handle, _)) = existing {
            let closed_id = win_handle.window_id();
            let _ = win_handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            self.reschedule_idle_memory_release_excluding(Some(closed_id), cx);
        }
    }

    /// Records tray popover closure and optional blur timestamp for click debouncing.
    pub(crate) fn on_popover_closed(&self, blurred_at: Option<Instant>) {
        let mut inner = self.inner.borrow_mut();
        if blurred_at.is_some() {
            inner.last_popover_blur = blurred_at;
        }
        inner.tray_popover = None;
    }

    fn persist_settings(&self, edit: impl FnOnce(&mut AppSettings)) -> Result<()> {
        let mut settings = self.services.settings.write();
        let mut next = settings.clone();
        edit(&mut next);
        next.save(self.services.storage.as_ref())?;
        *settings = next;
        Ok(())
    }

    /// Switches the active theme live while preserving user typography settings.
    pub fn set_theme(&self, theme_id: ThemeId, cx: &mut App) -> Result<()> {
        let (font_family, effective_px) = {
            let settings = self.services.settings.read();
            (
                settings.font_family.clone(),
                settings.effective_font_size_px(),
            )
        };
        let previous = self.services.settings.read().theme;
        apply_theme_with_typography(theme_id, font_family.as_deref(), effective_px, cx)?;
        if let Err(err) = self.persist_settings(|s| s.theme = theme_id) {
            apply_theme_with_typography(previous, font_family.as_deref(), effective_px, cx)?;
            return Err(err);
        }
        self.services
            .events
            .publish(&CoreEvent::ThemeChanged(theme_id));
        Ok(())
    }

    /// Persists the global UI animation toggle and syncs GPUI's `reduce_motion` state.
    pub fn set_animations_enabled(&self, enabled: bool, cx: &mut App) -> Result<()> {
        self.persist_settings(|s| s.animations_enabled = enabled)?;
        cx.set_reduce_motion(!enabled);
        Ok(())
    }

    /// Updates UI font family, base font size, and UI scale live and persists them.
    pub fn set_typography(
        &self,
        font_family: Option<String>,
        font_size: u16,
        ui_scale_percent: u16,
        cx: &mut App,
    ) -> Result<()> {
        let clean_family = font_family
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let clamped_size = font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        let clamped_scale = ui_scale_percent.clamp(MIN_UI_SCALE_PERCENT, MAX_UI_SCALE_PERCENT);
        let (theme, effective_px) = {
            let mut settings = self.services.settings.write();
            let mut next = settings.clone();
            next.font_family = clean_family.clone();
            next.font_size = clamped_size;
            next.ui_scale_percent = clamped_scale;
            next.save(self.services.storage.as_ref())?;
            let out = (next.theme, next.effective_font_size_px());
            *settings = next;
            out
        };
        apply_theme_with_typography(theme, clean_family.as_deref(), effective_px, cx)?;
        self.services.events.publish(&CoreEvent::SettingsChanged);
        self.notify_appearance_changed(cx);
        Ok(())
    }

    fn enqueue_index_update<T: Send + 'static>(
        &self,
        cx: &mut App,
        action: impl FnOnce(&HybridIndexEngine) -> T + Send + 'static,
    ) -> async_channel::Receiver<T> {
        let previous = self.inner.borrow_mut().index_update.take();
        let index = self.services.index_engine.clone();
        let events = self.services.events.clone();
        let (tx, rx) = async_channel::bounded(1);
        let task = cx.spawn(async move |cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_executor()
                .spawn(async move { action(&index) })
                .await;
            let _ = tx.try_send(result);
            events.publish(&CoreEvent::IndexStatusChanged);
            cx.update(|cx| cx.refresh_windows());
        });
        self.inner.borrow_mut().index_update = Some(task);
        rx
    }

    /// Updates index pause state and persists it to [`AppSettings`].
    pub fn set_index_paused(&self, paused: bool, cx: &mut App) -> Result<()> {
        self.persist_settings(|s| s.index_paused = paused)?;
        self.enqueue_index_update(cx, move |engine| engine.set_paused(paused));
        cx.refresh_windows();
        Ok(())
    }

    /// Persists `index_scope_preset` and applies the preset's effective roots asynchronously.
    pub fn set_index_scope_preset(
        &self,
        preset: IndexScopePreset,
        cx: &mut App,
    ) -> Result<async_channel::Receiver<Result<()>>> {
        self.persist_settings(|s| s.index_scope_preset = preset)?;
        self.services.events.publish(&CoreEvent::SettingsChanged);

        let services = self.services.clone();
        let controller = self.clone();
        let previous = self.inner.borrow_mut().index_update.take();
        let (tx, rx) = async_channel::bounded(1);
        let task = cx.spawn(async move |cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let connected = services.index_engine.is_service_connected();
            let observed = cx
                .background_executor()
                .spawn(async move { PlatformVolumes.volumes().context("无法读取卷信息") })
                .await;

            match observed {
                Ok(observed) => {
                    let mut next = services.settings.read().clone();
                    next.index_scope_preset = preset;
                    let bound = effective_bound_roots_for_mode(
                        &mut next,
                        &services.search_locations,
                        &observed,
                        connected,
                    );
                    if services.settings.read().index_root_bindings != next.index_root_bindings {
                        services.settings.write().index_root_bindings = next.index_root_bindings;
                    }
                    {
                        let mut inner = controller.inner.borrow_mut();
                        inner.last_applied_service_connected = connected;
                        inner.last_applied_bound_roots = Some(bound.clone());
                        inner.scope_sync_gen = inner.scope_sync_gen.wrapping_add(1);
                    }
                    let engine = services.index_engine.clone();
                    cx.background_executor()
                        .spawn(async move {
                            engine.apply_bound_roots(bound);
                        })
                        .await;
                    let _ = tx.try_send(Ok(()));
                    services.events.publish(&CoreEvent::IndexStatusChanged);
                    cx.update(|cx| cx.refresh_windows());
                }
                Err(err) => {
                    let _ = tx.try_send(Err(err));
                }
            }
        });
        self.inner.borrow_mut().index_update = Some(task);
        cx.refresh_windows();
        Ok(rx)
    }

    /// Asynchronously probes mounted volumes and merges current service volume statuses.
    pub fn volume_descriptors_snapshot(
        &self,
        cx: &mut App,
    ) -> async_channel::Receiver<VolumeOverviewSnapshot> {
        let engine = self.services.index_engine.clone();
        let settings = self.services.settings.read().clone();
        let locations = self.services.search_locations.clone();
        let (tx, rx) = async_channel::bounded(1);
        cx.spawn(async move |cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move {
                    let volumes = PlatformVolumes.volumes().unwrap_or_default();
                    let statuses = engine.volume_statuses();
                    let service_connected = engine.is_service_connected();
                    let file_roots =
                        resolve_search_scope_for_mode(&settings, &locations, service_connected)
                            .file_roots;
                    let max_file_size_set = settings.max_file_size_bytes.is_some();
                    VolumeOverviewSnapshot {
                        volumes,
                        statuses,
                        service_connected,
                        file_roots,
                        max_file_size_set,
                    }
                })
                .await;
            let _ = tx.try_send(snapshot);
        })
        .detach();
        rx
    }

    /// Updates OS auto-launch registration and persists it to [`AppSettings`].
    pub fn set_auto_launch(&self, enabled: bool, cx: &mut App) -> Result<()> {
        let Some(autolaunch) = &self.services.autolaunch else {
            return Err(anyhow!("当前环境不支持开机自启配置"));
        };
        let previous = autolaunch.is_enabled()?;
        if previous != enabled {
            autolaunch.set_enabled(enabled)?;
        }
        if let Err(err) = self.persist_settings(|s| s.auto_launch = enabled) {
            if previous != enabled
                && let Err(rollback) = autolaunch.set_enabled(previous)
            {
                tracing::error!(%rollback, "failed to restore auto-launch registration");
            }
            return Err(err);
        }
        self.services.events.publish(&CoreEvent::SettingsChanged);
        cx.refresh_windows();
        Ok(())
    }

    /// Persists the idle background memory-release delay (`None` disables idle release).
    pub fn set_search_auto_clear(&self, secs: Option<u32>, cx: &mut App) -> Result<()> {
        let clamped = secs.map(|s| s.min(MAX_SEARCH_AUTO_CLEAR_SECS));
        self.persist_settings(|s| s.search_auto_clear_secs = clamped)?;
        self.services.events.publish(&CoreEvent::SettingsChanged);
        self.reschedule_idle_memory_release(cx);
        cx.refresh_windows();
        Ok(())
    }

    /// Persists exclusion rules to SQLite and [`AppSettings`], then applies them incrementally.
    pub fn save_exclusions(
        &self,
        config: ExclusionConfig,
        cx: &mut App,
    ) -> Result<async_channel::Receiver<nianova_ext_sdk::Result<RuleDiff>>> {
        ExclusionMatcher::compile(&config)?;
        let services = self.services.clone();
        let controller = self.clone();
        let previous_task = self.inner.borrow_mut().index_update.take();
        let (tx, rx) = async_channel::bounded(1);
        let task = cx.spawn(async move |cx| {
            if let Some(previous) = previous_task {
                previous.await;
            }
            let observed = cx
                .background_executor()
                .spawn(async move { PlatformVolumes.volumes() })
                .await
                .unwrap_or_default();
            let result = (|| -> nianova_ext_sdk::Result<_> {
                let db = services.storage.db();
                let previous = db.list_exclusion_rules()?;
                let mut next = services.settings.read().clone();
                next.exclusion_volume_bindings.retain(|id, _| {
                    previous.iter().any(|old| {
                        &old.id == id
                            && config
                                .rules
                                .iter()
                                .any(|rule| &rule.id == id && rule.pattern == old.pattern)
                    })
                });
                let bound = configured_bound_exclusions(&mut next, &config, &observed);
                db.replace_exclusion_rules(&exclusion_rules_to_records(&config.rules))?;
                next.exclude_hidden = config.exclude_hidden;
                next.exclude_system = config.exclude_system;
                next.max_file_size_bytes = config.max_file_size_bytes;
                if let Err(err) = next.save(services.storage.as_ref()) {
                    if let Err(rollback) = db.replace_exclusion_rules(&previous) {
                        tracing::error!(%rollback, "failed to restore exclusion rules");
                    }
                    return Err(err);
                }
                *services.settings.write() = next;
                Ok(bound)
            })();
            let result = match result {
                Ok(bound) => {
                    let effective = effective_exclusions(services.storage.as_ref(), config);
                    let engine = services.index_engine.clone();
                    let matcher =
                        ExclusionMatcher::compile(&effective).expect("validated exclusion rules");
                    {
                        let mut inner = controller.inner.borrow_mut();
                        let catalog = &mut inner.launcher;
                        catalog.invalidate_and_prune(&matcher);
                        catalog.publish(&engine);
                    }
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            engine.set_bound_exclusions(bound);
                            engine.apply_exclusion_config(effective)
                        })
                        .await;
                    if result.is_ok() {
                        cx.update(|cx| controller.refresh_launcher_apps(cx));
                    }
                    result
                }
                Err(err) => Err(err),
            };
            let _ = tx.try_send(result);
            services.events.publish(&CoreEvent::IndexStatusChanged);
            cx.update(|cx| cx.refresh_windows());
        });
        self.inner.borrow_mut().index_update = Some(task);
        Ok(rx)
    }

    /// Persists index root directories and restarts background scanning.
    pub fn save_index_roots(
        &self,
        roots: Vec<String>,
        cx: &mut App,
    ) -> Result<async_channel::Receiver<Result<()>>> {
        self.save_index_roots_with_binding(roots, None, cx)
    }

    pub fn rebind_index_root(
        &self,
        root: String,
        cx: &mut App,
    ) -> Result<async_channel::Receiver<Result<()>>> {
        let roots = self.services.settings.read().index_roots.clone();
        self.save_index_roots_with_binding(roots, Some(root), cx)
    }

    fn save_index_roots_with_binding(
        &self,
        roots: Vec<String>,
        rebind: Option<String>,
        cx: &mut App,
    ) -> Result<async_channel::Receiver<Result<()>>> {
        let cleaned: Vec<String> = roots
            .into_iter()
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
            .collect();
        if cleaned.len() > 64 {
            anyhow::bail!("最多可配置 64 个索引目录");
        }
        let services = self.services.clone();
        let controller = self.clone();
        // Keep GPUI values on the main thread; only the storage and engine enter the background task.
        let storage = services.storage.clone();
        let previous = self.inner.borrow_mut().index_update.take();
        let (tx, rx) = async_channel::bounded(1);
        let task = cx.spawn(async move |cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_executor()
                .spawn(async move { PlatformVolumes.volumes().context("无法读取卷信息") })
                .await
                .and_then(|observed| {
                    let mut next = services.settings.read().clone();
                    next.index_roots = cleaned;
                    if let Some(path) = rebind {
                        let binding = BoundRoot::bind(PathBuf::from(&path), &observed);
                        if binding.volume.is_none() {
                            anyhow::bail!("该目录所在的卷当前不可用");
                        }
                        next.index_root_bindings.remove(&path);
                    }
                    let connected = services.index_engine.is_service_connected();
                    let bound = effective_bound_roots_for_mode(
                        &mut next,
                        &services.search_locations,
                        &observed,
                        connected,
                    );
                    next.save(storage.as_ref())?;
                    *services.settings.write() = next;
                    Ok((bound, connected))
                });
            match result {
                Ok((bound, connected)) => {
                    {
                        let mut inner = controller.inner.borrow_mut();
                        inner.last_applied_service_connected = connected;
                        inner.last_applied_bound_roots = Some(bound.clone());
                        inner.scope_sync_gen = inner.scope_sync_gen.wrapping_add(1);
                    }
                    let engine = services.index_engine.clone();
                    cx.background_executor()
                        .spawn(async move {
                            engine.apply_bound_roots(bound);
                        })
                        .await;
                    let _ = tx.try_send(Ok(()));
                    services.events.publish(&CoreEvent::IndexStatusChanged);
                    cx.update(|cx| cx.refresh_windows());
                }
                Err(err) => {
                    let _ = tx.try_send(Err(err));
                }
            }
        });
        self.inner.borrow_mut().index_update = Some(task);
        Ok(rx)
    }

    /// Enables or disables an extension, persists `disabled_extensions`, and syncs OS hotkeys.
    pub fn set_extension_enabled(&self, ext_id: &str, enabled: bool, cx: &mut App) -> Result<()> {
        let previous = self.services.ext_manager.read().is_enabled(ext_id);
        let toggle = self
            .services
            .ext_manager
            .write()
            .set_enabled(ext_id, enabled);
        let result = toggle.map_err(anyhow::Error::from).and_then(|()| {
            self.persist_settings(|s| {
                if enabled {
                    s.disabled_extensions.remove(ext_id);
                    s.enabled_extensions.insert(ext_id.to_owned());
                } else {
                    s.enabled_extensions.remove(ext_id);
                    s.disabled_extensions.insert(ext_id.to_owned());
                }
            })
        });
        if let Err(err) = result {
            if previous != self.services.ext_manager.read().is_enabled(ext_id)
                && let Err(rollback) = self
                    .services
                    .ext_manager
                    .write()
                    .set_enabled(ext_id, previous)
            {
                tracing::error!(%rollback, "failed to restore extension state");
            }
            self.sync_os_hotkeys();
            return Err(err);
        }
        if !enabled {
            let factories = self
                .services
                .ui_contributions
                .read()
                .window_factories_for(ext_id);
            for factory in factories {
                factory.close_window(cx);
            }
        }
        let failures = self.sync_os_hotkeys();
        if !failures.is_empty() {
            tracing::warn!(?failures, "some global hotkeys failed to sync after toggle");
        }
        self.notify_search_refresh(cx);
        cx.refresh_windows();
        Ok(())
    }

    /// Rebinds a hotkey with conflict detection and OS registration rollback.
    pub fn rebind_hotkey(
        &self,
        binding_id: &str,
        new_spec: HotkeySpec,
        cx: &mut App,
    ) -> Result<()> {
        self.change_hotkey(binding_id, Some(new_spec), cx)
    }

    fn rebind_os(&self, binding_id: &str, new_spec: HotkeySpec, cx: &mut App) -> Result<()> {
        let backend = self
            .services
            .hotkeys
            .clone()
            .ok_or_else(|| anyhow!("全局快捷键服务未初始化"))?;
        let inner = self.inner.clone();
        let rebind_res = {
            let mut mgr = self.services.ext_manager.write();
            mgr.hotkeys_mut().rebind(
                binding_id,
                new_spec.clone(),
                |spec| {
                    let os_id = backend.register(spec)?;
                    inner
                        .borrow_mut()
                        .registered_os_hotkeys
                        .insert(os_id, spec.clone());
                    Ok(os_id)
                },
                |os_id| {
                    let prev = inner.borrow_mut().registered_os_hotkeys.remove(&os_id);
                    if let Some(prev_spec) = prev
                        && let Err(err) = backend.unregister(&prev_spec)
                    {
                        tracing::warn!(
                            os_id,
                            hotkey = %prev_spec.display(),
                            error = %err,
                            "failed to unregister OS hotkey"
                        );
                    }
                },
            )
        };
        if let Err(err) = rebind_res {
            tracing::warn!(
                binding_id,
                hotkey = %new_spec.display(),
                error = %err,
                "failed to rebind OS hotkey"
            );
            let msg = format_hotkey_error_zh(&err);
            let capturing = self.inner.borrow().hotkey_capture_active;
            if !capturing
                && !matches!(
                    err,
                    NianovaError::Conflict(_)
                        | NianovaError::NotFound(_)
                        | NianovaError::InvalidInput(_)
                )
            {
                self.inner
                    .borrow_mut()
                    .os_hotkey_errors
                    .insert(binding_id.to_owned(), msg.clone());
                cx.refresh_windows();
            }
            return Err(anyhow!("{msg}"));
        }
        self.inner.borrow_mut().os_hotkey_errors.remove(binding_id);

        Ok(())
    }

    fn change_hotkey(
        &self,
        binding_id: &str,
        spec: Option<HotkeySpec>,
        cx: &mut App,
    ) -> Result<()> {
        let (slot, active) = {
            let mgr = self.services.ext_manager.read();
            let slot = mgr
                .all_hotkey_slots()
                .into_iter()
                .find(|s| s.id == binding_id)
                .ok_or_else(|| anyhow!("未找到快捷键槽位：{binding_id}"))?;
            let active = mgr.hotkeys().list().iter().any(|b| b.id == binding_id);
            if let Some(owner) = mgr
                .hotkeys()
                .check_conflict(binding_id, spec.as_ref().unwrap_or(&slot.default))
            {
                return Err(anyhow!("快捷键与「{owner}」冲突"));
            }
            (slot, active)
        };
        let next = spec.unwrap_or_else(|| slot.default.clone());
        if active {
            self.rebind_os(binding_id, next.clone(), cx)?;
        }
        if let Err(err) = self.persist_settings(|settings| {
            if next == slot.default {
                settings.hotkey_overrides.remove(binding_id);
            } else {
                settings
                    .hotkey_overrides
                    .insert(binding_id.to_owned(), next.clone());
            }
            if binding_id == CMD_SEARCH_TOGGLE {
                settings.quick_search_hotkey = next.clone();
            }
        }) {
            if active && let Err(rollback) = self.rebind_os(binding_id, slot.current, cx) {
                tracing::error!(%rollback, "failed to restore hotkey");
            }
            return Err(err);
        }
        {
            let mut manager = self.services.ext_manager.write();
            if next == slot.default {
                manager.clear_hotkey_override(binding_id);
            } else {
                manager.set_hotkey_override(binding_id, next);
            }
        }
        self.services.events.publish(&CoreEvent::HotkeysChanged);
        self.notify_hotkeys_changed(cx);
        cx.refresh_windows();
        Ok(())
    }

    /// Restores a declared shortcut, including one belonging to an inactive plugin.
    pub fn reset_hotkey_to_default(&self, binding_id: &str, cx: &mut App) -> Result<()> {
        self.change_hotkey(binding_id, None, cx)
    }

    /// Persists the host-owned context-menu presentation policy and refreshes open windows.
    pub fn save_context_menu_policy(&self, policy: ContextMenuPolicy, cx: &mut App) -> Result<()> {
        self.persist_settings(|s| s.context_menu_policy = policy.clone())?;
        self.services
            .ext_manager
            .write()
            .set_context_menu_policy(policy);
        self.services.events.publish(&CoreEvent::SettingsChanged);
        self.notify_search_refresh(cx);
        cx.refresh_windows();
        Ok(())
    }

    /// Persists or clears the default preview provider/view ID for a file extension.
    pub fn set_preview_route(
        &self,
        ext: &str,
        provider_id: Option<String>,
        cx: &mut App,
    ) -> Result<()> {
        let norm_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        if norm_ext.is_empty() {
            return Err(anyhow!("文件后缀不能为空"));
        }
        let cleaned_id = provider_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        self.persist_settings(|settings| match &cleaned_id {
            Some(id) => {
                settings.preview_routes.insert(norm_ext.clone(), id.clone());
            }
            None => {
                settings.preview_routes.remove(&norm_ext);
            }
        })?;
        self.services
            .ext_manager
            .write()
            .set_preview_route(&norm_ext, cleaned_id);
        self.services.events.publish(&CoreEvent::SettingsChanged);
        self.notify_search_refresh(cx);
        cx.refresh_windows();
        Ok(())
    }

    /// Returns the last OS registration error for `binding_id`, if any.
    pub fn os_hotkey_error(&self, binding_id: &str) -> Option<String> {
        self.inner
            .borrow()
            .os_hotkey_errors
            .get(binding_id)
            .cloned()
    }

    /// Returns a snapshot of all bindings that failed OS hotkey registration.
    pub fn os_hotkey_errors(&self) -> BTreeMap<String, String> {
        self.inner.borrow().os_hotkey_errors.clone()
    }

    /// Retries OS registration for a single active hotkey binding.
    pub fn retry_register_hotkey(&self, binding_id: &str, cx: &mut App) -> Result<()> {
        let backend = self
            .services
            .hotkeys
            .clone()
            .ok_or_else(|| anyhow!("全局快捷键服务未初始化"))?;
        let current_spec = self
            .services
            .ext_manager
            .read()
            .hotkeys()
            .list()
            .into_iter()
            .find(|b| b.id == binding_id)
            .map(|b| b.current)
            .ok_or_else(|| anyhow!("未找到已启用的快捷键槽位：{binding_id}"))?;

        let inner = self.inner.clone();
        let retry_res = {
            let mut mgr = self.services.ext_manager.write();
            mgr.hotkeys_mut().rebind(
                binding_id,
                current_spec,
                |spec| {
                    let os_id = backend.register(spec)?;
                    inner
                        .borrow_mut()
                        .registered_os_hotkeys
                        .insert(os_id, spec.clone());
                    Ok(os_id)
                },
                |os_id| {
                    let prev = inner.borrow_mut().registered_os_hotkeys.remove(&os_id);
                    if let Some(prev_spec) = prev
                        && let Err(err) = backend.unregister(&prev_spec)
                    {
                        tracing::warn!(
                            os_id,
                            hotkey = %prev_spec.display(),
                            error = %err,
                            "failed to unregister OS hotkey during retry"
                        );
                    }
                },
            )
        };

        match retry_res {
            Ok(()) => {
                self.inner.borrow_mut().os_hotkey_errors.remove(binding_id);
                self.notify_hotkeys_changed(cx);
                cx.refresh_windows();
                Ok(())
            }
            Err(err) => {
                tracing::warn!(
                    binding_id,
                    error = %err,
                    "failed to retry OS hotkey registration"
                );
                let msg = format_hotkey_error_zh(&err);
                self.inner
                    .borrow_mut()
                    .os_hotkey_errors
                    .insert(binding_id.to_owned(), msg.clone());
                cx.refresh_windows();
                Err(anyhow!("{msg}"))
            }
        }
    }

    /// Retries OS registration for all currently unregistered active hotkey bindings.
    pub fn retry_all_failed_hotkeys(&self, cx: &mut App) -> Vec<(String, String)> {
        let failures = self.sync_os_hotkeys();
        self.notify_hotkeys_changed(cx);
        cx.refresh_windows();
        failures
    }

    /// Synchronizes all active hotkey bindings and drains deferred unregistrations.
    pub fn sync_os_hotkeys(&self) -> Vec<(String, String)> {
        let Some(backend) = self.services.hotkeys.clone() else {
            return Vec::new();
        };
        let inner = self.inner.clone();
        let (failures, binding_states) = {
            let mut mgr = self.services.ext_manager.write();
            let failures = mgr.hotkeys_mut().sync_os_hotkeys(
                |spec| {
                    let os_id = backend.register(spec)?;
                    inner
                        .borrow_mut()
                        .registered_os_hotkeys
                        .insert(os_id, spec.clone());
                    Ok(os_id)
                },
                |os_id| {
                    let prev = inner.borrow_mut().registered_os_hotkeys.remove(&os_id);
                    if let Some(prev_spec) = prev
                        && let Err(err) = backend.unregister(&prev_spec)
                    {
                        tracing::warn!(
                            os_id,
                            hotkey = %prev_spec.display(),
                            error = %err,
                            "failed to unregister stale OS hotkey"
                        );
                    }
                },
            );
            let states: HashMap<String, bool> = mgr
                .hotkeys()
                .list()
                .into_iter()
                .map(|b| (b.id, b.os_id.is_some()))
                .collect();
            (failures, states)
        };
        let formatted: Vec<(String, String)> = failures
            .into_iter()
            .map(|(id, err)| (id, format_hotkey_error_zh(&err)))
            .collect();
        {
            let mut inner_mut = self.inner.borrow_mut();
            inner_mut
                .os_hotkey_errors
                .retain(|id, _| binding_states.get(id) == Some(&false));
            for (id, err) in &formatted {
                inner_mut.os_hotkey_errors.insert(id.clone(), err.clone());
            }
        }
        formatted
    }

    /// Temporarily releases all OS-registered hotkeys while recording a new shortcut.
    ///
    /// Idempotent if called while capture mode is already active.
    pub fn begin_hotkey_capture(&self) {
        {
            let mut inner = self.inner.borrow_mut();
            if inner.hotkey_capture_active {
                return;
            }
            inner.hotkey_capture_active = true;
        }
        let os_ids = self
            .services
            .ext_manager
            .write()
            .hotkeys_mut()
            .suspend_os_hotkeys();
        if let Some(backend) = self.services.hotkeys.clone() {
            let specs: Vec<HotkeySpec> = {
                let mut inner = self.inner.borrow_mut();
                let mut collected = Vec::with_capacity(os_ids.len());
                for os_id in os_ids {
                    if let Some(spec) = inner.registered_os_hotkeys.remove(&os_id) {
                        collected.push(spec);
                    }
                }
                for (_, spec) in inner.registered_os_hotkeys.drain() {
                    collected.push(spec);
                }
                collected
            };
            for spec in specs {
                if let Err(err) = backend.unregister(&spec) {
                    tracing::warn!(
                        hotkey = %spec.display(),
                        error = %err,
                        "failed to unregister OS hotkey while entering capture mode"
                    );
                }
            }
        }
    }

    /// Exits hotkey capture mode and re-registers all suspended global hotkeys.
    ///
    /// Idempotent if capture mode is not active. Returns any `(binding_id, error)` restore failures.
    pub fn end_hotkey_capture(&self) -> Vec<(String, String)> {
        {
            let mut inner = self.inner.borrow_mut();
            if !inner.hotkey_capture_active {
                return Vec::new();
            }
            inner.hotkey_capture_active = false;
        }
        let failures = self.sync_os_hotkeys();
        if !failures.is_empty() {
            tracing::warn!(
                ?failures,
                "some global hotkeys failed to restore after capture mode"
            );
        }
        failures
    }

    /// Routes a pressed OS hotkey ID to its registered command.
    pub fn handle_os_hotkey(&self, os_id: u32, cx: &mut App) {
        if self.inner.borrow().hotkey_capture_active {
            tracing::debug!(os_id, "global hotkey ignored during hotkey capture");
            return;
        }
        let target = self
            .services
            .ext_manager
            .read()
            .hotkeys()
            .lookup_command_by_os_id(os_id);
        if let Some((binding_id, cmd_id)) = target {
            tracing::debug!(os_id, binding_id, cmd_id, "global hotkey triggered");
            if let Err(err) = self.execute_command(&cmd_id, None, cx) {
                tracing::warn!(cmd_id, error = %err, "hotkey command failed");
            }
        } else {
            tracing::debug!(os_id, "unmapped global hotkey event ignored");
        }
    }

    /// Executes a core or extension-provided file context-menu action on `entry`.
    ///
    /// Win32 Shell operations (`open_path`, `reveal_in_explorer`, `move_to_trash`) run on
    /// background threads so nested modal/DDE message loops never re-enter GPUI's borrows.
    pub fn execute_file_action(
        &self,
        action_id: &str,
        entry: &FileEntry,
        cx: &mut App,
    ) -> Result<()> {
        match action_id {
            CMD_FILE_OPEN => {
                let file_ops = Arc::clone(&self.services.file_ops);
                let storage = Arc::clone(&self.services.storage);
                let mru_cache = self.services.mru_cache.clone();
                let index = self.services.index_engine.clone();
                let path = PathBuf::from(&entry.path);
                let identity = index.expected_volume_key(&path);
                let path_str = entry.path.clone();
                let name = entry.name.clone();
                let category_label = entry.category.label();
                std::thread::Builder::new()
                    .name("nianova-shell-open".into())
                    .spawn(move || {
                        if !index.verify_expected_volume(&path, identity.as_ref()) { return; }
                        match file_ops.open_path(&path) {
                            Ok(()) if index.verify_expected_volume(&path, identity.as_ref()) => {
                                let (volume, key) = identity.as_ref().map_or((None, path_str.as_str()), |(volume, key)| (Some(volume.as_str()), key.as_str()));
                                match storage.db().record_mru_with_volume(&path_str, &name, category_label, volume, key) {
                                    Ok(()) => mru_cache.invalidate(),
                                    Err(err) => tracing::warn!(error = %err, "failed to record MRU open"),
                                }
                            }
                            Err(err) => tracing::error!(path = %path_str, error = %err, "failed to open path"),
                            Ok(()) => {}
                        }
                    })
                    .with_context(|| format!("无法启动打开线程：{}", entry.name))?;
                // SearchView may still be borrowed by its Enter or menu callback.
                let controller = self.clone();
                cx.defer(move |cx| controller.hide_search("open_item", cx));
                Ok(())
            }
            CMD_FILE_REVEAL => {
                let file_ops = Arc::clone(&self.services.file_ops);
                let path = PathBuf::from(&entry.path);
                let path_str = entry.path.clone();
                std::thread::Builder::new()
                    .name("nianova-shell-reveal".into())
                    .spawn(move || {
                        if let Err(err) = file_ops.reveal_in_explorer(&path) {
                            tracing::error!(
                                path = %path_str,
                                error = %err,
                                "failed to reveal path in explorer"
                            );
                        }
                    })
                    .with_context(|| format!("无法启动定位线程：{}", entry.name))?;
                Ok(())
            }
            CMD_FILE_RUN_AS_ADMIN => {
                if entry.is_dir {
                    return Err(anyhow!("目录不支持以管理员身份运行"));
                }
                let file_ops = Arc::clone(&self.services.file_ops);
                let path = PathBuf::from(&entry.path);
                let controller = self.clone();
                cx.spawn(async move |cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { file_ops.open_path_as_admin(&path) })
                        .await;
                    cx.update(|cx| match result {
                        Ok(()) => controller.hide_search("open_item", cx),
                        Err(err) => {
                            tracing::warn!(%err, "failed to run file as admin");
                            controller.set_search_status(format!("管理员运行失败：{err}"), cx);
                        }
                    });
                })
                .detach();
                Ok(())
            }
            CMD_FILE_COPY_PATH => {
                cx.write_to_clipboard(ClipboardItem::new_string(entry.path.clone()));
                Ok(())
            }
            CMD_FILE_DELETE => {
                let file_ops = Arc::clone(&self.services.file_ops);
                let path = PathBuf::from(&entry.path);
                let index = self.services.index_engine.clone();
                let expected = index.expected_volume_key(&path);
                let path_str = entry.path.clone();
                let (done_tx, done_rx) = async_channel::bounded::<bool>(1);
                std::thread::Builder::new()
                    .name("nianova-shell-trash".into())
                    .spawn(move || {
                        if !index.verify_expected_volume(&path, expected.as_ref()) {
                            let _ = done_tx.try_send(false);
                            return;
                        }
                        match file_ops.move_to_trash(&path) {
                            Ok(()) => {
                                let _ = done_tx.try_send(true);
                            }
                            Err(err) => {
                                tracing::error!(
                                    path = %path_str,
                                    error = %err,
                                    "failed to move path to trash"
                                );
                                let _ = done_tx.try_send(false);
                            }
                        }
                    })
                    .with_context(|| format!("无法启动回收站线程：{}", entry.name))?;
                let controller = self.clone();
                cx.spawn(async move |cx| {
                    if let Ok(true) = done_rx.recv().await {
                        cx.update(|cx| controller.notify_search_refresh(cx));
                    }
                })
                .detach();
                Ok(())
            }
            other => {
                if self.route_window_command(other, Some(&entry.path), cx)? {
                    return Ok(());
                }
                // A plugin can persist clipboard history here. Serialize the writes
                // in click order without holding the manager lock across I/O.
                let run = self.services.ext_manager.read().prepare_command(other)?;
                let path = entry.path.clone();
                let previous = self.inner.borrow_mut().file_action.take();
                let controller = self.clone();
                let task = cx.spawn(async move |cx| {
                    if let Some(previous) = previous {
                        previous.await;
                    }
                    let result = cx
                        .background_executor()
                        .spawn(async move { run(Some(&path)) })
                        .await;
                    if let Err(err) = result {
                        tracing::warn!(%err, "context menu command failed");
                        cx.update(|cx| {
                            controller.set_search_status(format!("操作失败：{err}"), cx)
                        });
                    }
                });
                self.inner.borrow_mut().file_action = Some(task);
                Ok(())
            }
        }
    }

    /// Run filesystem operations off the event loop, including shell-backed volumes.
    pub fn rename_file(
        &self,
        entry: FileEntry,
        new_name: String,
        cx: &App,
    ) -> gpui_kit::Task<Result<PathBuf>> {
        let ops = self.services.file_ops.clone();
        let index = self.services.index_engine.clone();
        let expected = index.expected_volume_key(Path::new(&entry.path));
        cx.background_executor().spawn(async move {
            if !index.verify_expected_volume(Path::new(&entry.path), expected.as_ref()) {
                anyhow::bail!("文件所在的卷已更改，请重新搜索");
            }
            ops.rename_path(Path::new(&entry.path), &new_name)
                .with_context(|| format!("重命名失败：{} -> {new_name}", entry.name))
        })
    }

    /// Clears rebuildable storage buckets without blocking the settings window.
    pub fn clear_rebuildable_cache(&self, cx: &App) -> gpui_kit::Task<Result<u64>> {
        let storage = self.services.storage.clone();
        cx.background_executor().spawn(async move {
            let cache = storage.clear_bucket(StorageBucket::Cache)?;
            let temp = storage.clear_bucket(StorageBucket::Temp)?;
            Ok(cache + temp)
        })
    }

    /// Opens the resolved physical storage root directory in the OS file manager on a background thread.
    pub fn open_data_dir(&self) -> Result<()> {
        let root = self.services.storage.info().root_dir.clone();
        let file_ops = Arc::clone(&self.services.file_ops);
        let root_for_ctx = root.clone();
        std::thread::Builder::new()
            .name("nianova-shell-open-dir".into())
            .spawn(move || {
                if let Err(err) = file_ops.open_path(&root) {
                    tracing::error!(
                        path = %root.display(),
                        error = %err,
                        "failed to open data directory"
                    );
                }
            })
            .with_context(|| format!("无法打开数据目录：{}", root_for_ctx.display()))?;
        Ok(())
    }

    pub(crate) fn build_extension_ui_context(&self, ext_id: &str) -> Option<ExtensionUiContext> {
        let (ext_storage, clipboard, notifier) = {
            let mgr = self.services.ext_manager.read();
            (
                mgr.ui_storage_for(ext_id)?,
                mgr.clipboard_for(ext_id),
                mgr.notifier_for(ext_id),
            )
        };
        let mgr_arc = Arc::clone(&self.services.ext_manager);
        let ext_id_cb = ext_id.to_owned();
        Some(ExtensionUiContext::new(
            ext_id.to_owned(),
            ext_storage,
            clipboard,
            notifier,
            Arc::new(move |app| {
                mgr_arc.write().notify_settings_changed(&ext_id_cb);
                app.refresh_windows();
            }),
        ))
    }

    fn hotkey_hint_for_command(&self, cmd_id: &str) -> Option<String> {
        self.services
            .ext_manager
            .read()
            .hotkeys()
            .list()
            .into_iter()
            .find(|b| b.command_id == cmd_id)
            .map(|b| b.current.display())
    }

    /// Schedules an owned window contribution after the current GPUI update cycle.
    fn route_window_command(
        &self,
        cmd_id: &str,
        payload: Option<&str>,
        cx: &mut App,
    ) -> Result<bool> {
        let Some(factory) = self
            .services
            .ui_contributions
            .read()
            .window_factory_for(cmd_id)
        else {
            return Ok(false);
        };
        let verify_activation = self
            .services
            .ext_manager
            .read()
            .prepare_window_command(cmd_id, factory.extension_id())?;
        if factory.requires_payload() && payload.is_none() {
            return Err(anyhow!("插件命令缺少参数：{cmd_id}"));
        }
        let cmd_id = cmd_id.to_owned();
        let payload = payload.map(str::to_owned);
        let controller = self.clone();
        let queued_at = std::time::Instant::now();
        cx.defer(move |cx| {
            let dispatched_at = Instant::now();
            tracing::debug!(
                cmd_id,
                queue_ms = dispatched_at.duration_since(queued_at).as_millis() as u64,
                "plugin window command dispatched"
            );
            let result = (|| -> Result<()> {
                verify_activation()?;
                let ext_id = factory.extension_id();
                let ui = controller
                    .build_extension_ui_context(ext_id)
                    .ok_or_else(|| anyhow!("无法为插件 {ext_id} 初始化窗口上下文"))?;
                let slot_ctx = WindowSlotContext::new(
                    ui,
                    Arc::new(PlatformHostWindowActions),
                    !controller.smoke_mode(),
                )
                .with_hotkey_hint(controller.hotkey_hint_for_command(&cmd_id));
                let graphics_ready = cx.graphical_environment().is_some();
                let ensure_at = Instant::now();
                let attached = ensure_windowed(cx);
                tracing::debug!(
                    cmd_id,
                    graphics_ready,
                    attached,
                    context_ms = ensure_at.duration_since(dispatched_at).as_millis() as u64,
                    ensure_windowed_ms = ensure_at.elapsed().as_millis() as u64,
                    "plugin window graphics ready check returned"
                );
                if !attached {
                    return Err(anyhow!("无法恢复 GPUI 图形会话以打开窗口：{cmd_id}"));
                }
                tracing::debug!(
                    cmd_id,
                    elapsed_ms = queued_at.elapsed().as_millis() as u64,
                    "plugin window factory ready"
                );
                factory.open_with_context(payload.as_deref(), &slot_ctx, cx)?;
                controller.cancel_idle_memory_release();
                Ok(())
            })();
            if let Err(err) = result {
                tracing::warn!(cmd_id, %err, "plugin window command failed");
                controller.set_search_status(format!("操作失败：{err}"), cx);
            }
        });
        Ok(true)
    }

    /// Dispatches a core command directly or delegates extension commands to [`ExtensionManager`].
    pub fn execute_command(&self, cmd_id: &str, payload: Option<&str>, cx: &mut App) -> Result<()> {
        match cmd_id {
            CMD_SEARCH_TOGGLE => {
                self.open_or_toggle_search(true, None, cx);
                Ok(())
            }
            CMD_SEARCH_FULL => {
                self.open_or_toggle_search(false, Some(SearchMode::Full), cx);
                Ok(())
            }
            CMD_SETTINGS_OPEN => {
                self.open_settings(SettingsTab::General, cx);
                Ok(())
            }
            CMD_APP_QUIT => {
                self.quit(cx);
                Ok(())
            }
            other => {
                if self.route_window_command(other, payload, cx)? {
                    return Ok(());
                }
                self.services
                    .ext_manager
                    .read()
                    .execute_command(other, payload)
                    .map_err(|err| anyhow!("{err}"))
            }
        }
    }

    /// Unregisters OS hotkeys, closes plugin windows, stops background indexing, and quits.
    pub fn quit(&self, cx: &mut App) {
        self.inner.borrow_mut().hotkey_capture_active = false;
        let factories = self.services.ui_contributions.read().all_window_factories();
        for factory in factories {
            factory.close_window(cx);
        }
        if let Some(backend) = self.services.hotkeys.clone() {
            let specs: Vec<HotkeySpec> = self
                .inner
                .borrow_mut()
                .registered_os_hotkeys
                .drain()
                .map(|(_, spec)| spec)
                .collect();
            for spec in specs {
                if let Err(err) = backend.unregister(&spec) {
                    tracing::warn!(
                        hotkey = %spec.display(),
                        error = %err,
                        "failed to unregister hotkey on quit"
                    );
                }
            }
        }
        // The application owns shutdown and joins the engine after the GPUI loop exits.
        cx.quit();
    }

    /// Updates auto-check / auto-download preferences and notifies the updater service.
    pub fn set_update_preferences(
        &self,
        auto_check: bool,
        auto_download: bool,
        cx: &mut App,
    ) -> Result<()> {
        self.persist_settings(|s| {
            s.update.auto_check = auto_check;
            s.update.auto_download = auto_download;
        })?;
        if let Some(svc) = self.services.updater.as_ref() {
            svc.set_auto_download(auto_download);
        }
        self.services.events.publish(&CoreEvent::SettingsChanged);
        cx.refresh_windows();
        Ok(())
    }

    /// Marks `version` as skipped in settings and notifies the updater service.
    pub fn skip_update_version(&self, version: &str, cx: &mut App) -> Result<()> {
        let skipped = version.trim().to_owned();
        if skipped.is_empty() {
            return Ok(());
        }
        self.persist_settings(|s| s.update.skipped_version = Some(skipped.clone()))?;
        if let Some(svc) = self.services.updater.as_ref() {
            svc.skip_version(&skipped);
        }
        self.services.events.publish(&CoreEvent::SettingsChanged);
        self.notify_update_state_changed(cx);
        Ok(())
    }

    /// Initiates update handoff. Returns `Ok(false)` when user cancels UAC (app stays alive).
    pub fn request_apply_update(&self, cx: &mut App) -> Result<bool> {
        let Some(svc) = self.services.updater.as_ref() else {
            return Err(anyhow!("当前环境未启用更新服务"));
        };
        let proceed = svc.prepare_and_request_apply()?;
        if proceed {
            self.quit(cx);
        }
        Ok(proceed)
    }

    /// Launches the downloaded installer in GUI mode for incompatible major/policy upgrades.
    pub fn open_update_gui_installer(&self) -> Result<()> {
        let Some(svc) = self.services.updater.as_ref() else {
            return Err(anyhow!("当前环境未启用更新服务"));
        };
        svc.open_gui_installer()
    }

    /// Opens the release notes page in the default browser.
    pub fn open_update_release_page(&self, url: &str) -> Result<()> {
        let Some(svc) = self.services.updater.as_ref() else {
            return Err(anyhow!("当前环境未启用更新服务"));
        };
        svc.open_release_page(url)
    }

    /// Notifies open settings and tray windows to refresh update status and badges.
    pub fn notify_update_state_changed(&self, cx: &mut App) {
        let (settings_win, tray_win) = {
            let inner = self.inner.borrow();
            (inner.settings_window.clone(), inner.tray_popover.clone())
        };
        if let Some((win_handle, view)) = settings_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_update_state(cx));
            });
        }
        if let Some((win_handle, view)) = tray_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_update_state(cx));
            });
        }
    }

    /// Notifies any open search, settings, or tray popover view to refresh live index stats.
    pub fn notify_index_status_changed(&self, cx: &mut App) {
        let (search_win, settings_win, tray_win) = {
            let inner = self.inner.borrow();
            (
                inner.search_window.clone(),
                inner.settings_window.clone(),
                inner.tray_popover.clone(),
            )
        };
        if let Some((win_handle, view)) = search_win {
            let _ = win_handle.update(cx, |_, window, cx| {
                view.update(cx, |this, cx| this.refresh_index_status(window, cx));
            });
        }
        if let Some((win_handle, view)) = settings_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_index_status(cx));
            });
        }
        if let Some((win_handle, view)) = tray_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_index_status(cx));
            });
        }
    }

    fn notify_appearance_changed(&self, cx: &mut App) {
        let existing = self.inner.borrow().search_window.clone();
        if let Some((win_handle, view)) = existing {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_appearance(cx));
            });
        }
        cx.refresh_windows();
    }

    fn notify_search_refresh(&self, cx: &mut App) {
        let existing = self.inner.borrow().search_window.clone();
        if let Some((win_handle, view)) = existing {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_search(cx));
            });
        }
    }

    /// Updates the status bar text in the search window, if it is currently open and visible.
    pub fn set_search_status(&self, message: String, cx: &mut App) {
        let existing = self.inner.borrow().search_window.clone();
        if let Some((win_handle, view)) = existing {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| {
                    if this.is_visible() {
                        this.set_status_message(message, cx);
                    } else {
                        tracing::warn!(message = %message, "status notification dropped while search window is hidden");
                    }
                });
            });
        } else {
            tracing::warn!(message = %message, "status notification dropped while search window is hidden");
        }
    }

    /// Notifies an active plugin that its settings changed and refreshes search UI.
    pub fn notify_extension_settings_changed(&self, ext_id: &str, cx: &mut App) {
        self.services
            .ext_manager
            .write()
            .notify_settings_changed(ext_id);
        self.notify_search_refresh(cx);
        cx.refresh_windows();
    }

    fn notify_hotkeys_changed(&self, cx: &mut App) {
        let (search_win, tray_win) = {
            let inner = self.inner.borrow();
            (inner.search_window.clone(), inner.tray_popover.clone())
        };
        if let Some((win_handle, view)) = search_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_hotkeys(cx));
            });
        }
        if let Some((win_handle, view)) = tray_win {
            let _ = win_handle.update(cx, |_, _, cx| {
                view.update(cx, |this, cx| this.refresh_hotkeys(cx));
            });
        }
    }
}

/// Runs the automated Phase 1 end-to-end UI smoke sequence for `--smoke-test`.
pub fn run_smoke_sequence(controller: UiController, cx: &mut App) {
    cx.spawn(async move |cx| {
        let timer = |ms: u64| cx.background_executor().timer(Duration::from_millis(ms));
        tracing::info!("SMOKE: idle baseline (0 visible windows)");

        // Step 0: Verify QuitMode::Explicit keeps the app alive after sole window closes.
        timer(250).await;
        tracing::info!("SMOKE: step 0 - open and close sole TrayPopover (must stay alive)");
        let work = PlatformWindow::primary_work_area();
        let fake_icon = PhysRect {
            x: work.x + work.w - 140,
            y: work.y + work.h + 4,
            w: 24,
            h: 24,
        };
        cx.update(|cx| controller.toggle_tray_popover(Some(fake_icon), cx));
        timer(300).await;
        cx.update(|cx| controller.close_tray_popover(cx));
        timer(250).await;
        tracing::info!("SMOKE: step 0 passed - app remained alive after closing sole window");

        // Step 1: Cold open SearchWindow.
        tracing::info!("SMOKE: step 1 - cold open SearchWindow");
        cx.update(|cx| controller.open_or_toggle_search(false, None, cx));
        timer(600).await;

        // Step 2: Animate Quick -> Full (280ms).
        tracing::info!("SMOKE: step 2 - animate Quick -> Full (280ms)");
        cx.update(|cx| controller.open_or_toggle_search(true, None, cx));
        timer(700).await;

        // Step 3: Theme switch Teal -> Dark -> Teal while Full Search is open.
        tracing::info!("SMOKE: step 3 - theme switch Teal -> Dark -> Teal in Full mode");
        cx.update(|cx| {
            if let Err(err) = controller.set_theme(ThemeId::Dark, cx) {
                tracing::error!(error = %err, "SMOKE: failed to switch to Dark theme");
            }
        });
        timer(350).await;
        cx.update(|cx| {
            if let Err(err) = controller.set_theme(ThemeId::Teal, cx) {
                tracing::error!(error = %err, "SMOKE: failed to switch back to Teal theme");
            }
        });
        timer(300).await;

        // Step 4: Animate Full -> Quick (280ms).
        tracing::info!("SMOKE: step 4 - animate Full -> Quick (280ms)");
        cx.update(|cx| controller.open_or_toggle_search(true, None, cx));
        timer(700).await;

        // Step 5: Open SettingsWindow and walk through all 6 tabs.
        tracing::info!("SMOKE: step 5 - open SettingsWindow and cycle all 6 tabs");
        cx.update(|cx| controller.open_settings(SettingsTab::General, cx));
        timer(350).await;
        for &tab in SettingsTab::all().iter().skip(1) {
            cx.update(|cx| controller.open_settings(tab, cx));
            timer(200).await;
        }
        cx.update(|cx| controller.close_settings(cx));
        timer(250).await;

        // Step 5b: Dynamically open & close standalone windows for all active plugin factories.
        let all_factories = controller
            .services()
            .ui_contributions
            .read()
            .all_window_factories();
        let plugin_factories: Vec<_> = {
            let mgr = controller.services().ext_manager.read();
            all_factories
                .into_iter()
                .filter(|f| mgr.is_active(f.extension_id()) && !f.requires_payload())
                .collect()
        };
        for factory in plugin_factories {
            let cmd_id = factory.command_id().to_owned();
            cx.update(|cx| {
                if let Err(err) = controller.execute_command(&cmd_id, None, cx) {
                    tracing::error!(
                        cmd_id = %cmd_id,
                        error = %err,
                        "SMOKE: failed to open plugin window"
                    );
                }
            });
            timer(250).await;
            cx.update(|cx| factory.close_window(cx));
            timer(150).await;
            tracing::info!("SMOKE: plugin window opened/closed cmd_id={cmd_id}");
        }

        // Step 6: Open & close TrayPopover.
        tracing::info!("SMOKE: step 6 - open & close TrayPopover");
        cx.update(|cx| controller.toggle_tray_popover(Some(fake_icon), cx));
        timer(400).await;
        cx.update(|cx| controller.close_tray_popover(cx));
        timer(250).await;

        // Step 7: Quit cleanly.
        tracing::info!("SMOKE: step 7 - smoke sequence complete; quitting cleanly");
        cx.update(|cx| controller.quit(cx));
    })
    .detach();
}

#[cfg(test)]
mod launcher_tests {
    use super::*;

    #[test]
    fn launcher_refresh_rejects_stale_catalog() {
        let mut catalog = LauncherCatalog::default();
        catalog.generation += 1;
        assert!(!catalog.replace(0, Vec::new()));
        assert!(catalog.replace(1, Vec::new()));
    }

    #[test]
    fn launcher_refresh_retains_failed_sources_and_removes_successful_empty_sources() {
        use nianova_platform::BuiltinAppScope;
        let mut catalog = LauncherCatalog::default();
        let batch = |source, complete, names: &[&str]| AppDiscoveryBatch {
            source,
            complete,
            entries: names
                .iter()
                .map(|name| nianova_platform::DiscoveredApp {
                    target: nianova_platform::DiscoveredAppTarget::Shell {
                        aumid: name.to_string(),
                        display_name: name.to_string(),
                    },
                    root: PathBuf::from("C:/Apps").join(name),
                    scope: BuiltinAppScope::InstalledApps,
                    launch_target: None,
                    activity_ts: 0,
                })
                .collect(),
        };
        assert!(catalog.replace(
            0,
            vec![
                batch(
                    AppDiscoverySource::AppsFolder,
                    true,
                    &["package-a", "package-b"]
                ),
                batch(AppDiscoverySource::Registry, true, &["registered"]),
            ]
        ));
        assert!(catalog.replace(
            0,
            vec![
                batch(AppDiscoverySource::AppsFolder, false, &["package-a"]),
                batch(AppDiscoverySource::Registry, true, &[]),
            ]
        ));
        assert_eq!(catalog.apps.len(), 2);
        assert!(catalog.replace(0, vec![batch(AppDiscoverySource::AppsFolder, true, &[])]));
        assert!(catalog.apps.is_empty());
    }

    #[test]
    fn launcher_prunes_cached_shortcuts_when_target_glob_is_excluded() {
        use nianova_index::ExclusionRuleKind;
        use nianova_platform::{AppLaunchTarget, BuiltinAppScope, DiscoveredAppTarget};
        let mut catalog = LauncherCatalog::default();
        assert!(catalog.replace(
            0,
            vec![AppDiscoveryBatch {
                source: AppDiscoverySource::AppsFolder,
                complete: true,
                entries: vec![DiscoveredApp {
                    target: DiscoveredAppTarget::Shell {
                        aumid: "Editor".into(),
                        display_name: "Editor".into()
                    },
                    root: "C:/Apps".into(),
                    activity_ts: 0,
                    scope: BuiltinAppScope::InstalledApps,
                    launch_target: Some(AppLaunchTarget {
                        path: "C:/Apps/current/editor.exe".into(),
                        resolved_path: Some("C:/Apps/v1/editor.exe".into()),
                        activity_ts: 0,
                        arguments: None,
                        size_bytes: 1,
                        is_hidden: false,
                        is_system: false,
                    }),
                }],
            }]
        ));
        assert_eq!(catalog.apps.len(), 1);
        let matcher = ExclusionMatcher::compile(&ExclusionConfig {
            rules: vec![ExclusionRule {
                id: "target".into(),
                kind: ExclusionRuleKind::GlobPattern,
                pattern: "**/v1/editor.exe".into(),
                enabled: true,
                source_pack: None,
            }],
            ..Default::default()
        })
        .unwrap();
        catalog.invalidate_and_prune(&matcher);
        assert!(catalog.apps.is_empty());
        assert!(catalog.sources[0].entries.is_empty());
    }

    #[test]
    fn shell_launcher_records_usage_only_after_success() {
        let recorded = std::cell::Cell::new(0);
        let record = || recorded.set(recorded.get() + 1);
        assert!(
            launch_and_record(|| Err(NianovaError::Platform("not found".into())), record).is_err()
        );
        assert_eq!(recorded.get(), 0);
        launch_and_record(|| Ok(()), record).unwrap();
        assert_eq!(recorded.get(), 1);
    }
}

#[cfg(test)]
mod exclusion_regression_tests {
    use super::*;
    use nianova_index::ExclusionMatcher;
    use nianova_store::{AppDataPaths, RunMode, SqliteAppStorage, StorageScope};

    fn storage(root: &Path) -> SqliteAppStorage {
        SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: root.to_path_buf(),
        })
        .unwrap()
    }

    #[test]
    fn old_sqlite_exclusions_migrate_once_and_preserve_user_choices() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage(temp.path());
        let db = storage.db();
        db.set_app_setting("exclusions_seeded", &serde_json::json!(true))
            .unwrap();
        let mut original = exclusion_rules_to_records(&preset_rule_packs());
        let added_ids = [
            "preset.sys.appdata_locallow",
            "preset.sys.appdata_local_crashdumps",
            "preset.sys.appdata_local_d3dscache",
            "preset.sys.appdata_local_google_chrome_user_data",
            "preset.sys.appdata_local_microsoft_edge_user_data",
            "preset.sys.appdata_local_nvidia",
        ];
        original.retain(|row| {
            !added_ids.contains(&row.id.as_str())
                && !row.id.starts_with("preset.sys.v3.")
                && row.id != "preset.dev.node_modules"
        });
        original
            .iter_mut()
            .find(|row| row.id == "preset.sys.windows")
            .unwrap()
            .enabled = false;
        original.push(ExclusionRuleRecord {
            id: "custom.tester".into(),
            kind: "directory".into(),
            pattern: r"D:\personal-cache".into(),
            enabled: true,
            source_pack: None,
            created_at: 42,
        });
        db.replace_exclusion_rules(&original).unwrap();

        assert!(seed_preset_exclusions_if_needed(&storage).unwrap());
        assert_eq!(
            db.get_app_setting("exclusions_preset_version").unwrap(),
            Some(serde_json::json!(3))
        );
        let mut migrated = db.list_exclusion_rules().unwrap();
        let new_system_rules = preset_rule_packs()
            .into_iter()
            .filter(|rule| rule.id.starts_with("preset.sys.v3."));
        assert_eq!(
            migrated.len(),
            original.len() + added_ids.len() + new_system_rules.count()
        );
        for row in &original {
            let actual = migrated.iter().find(|actual| actual.id == row.id).unwrap();
            assert_eq!(actual.enabled, row.enabled, "{}", row.id);
            assert_eq!(actual.kind, row.kind, "{}", row.id);
            assert_eq!(actual.pattern, row.pattern, "{}", row.id);
            assert_eq!(actual.source_pack, row.source_pack, "{}", row.id);
            assert_eq!(actual.created_at, row.created_at, "{}", row.id);
        }
        for id in added_ids {
            assert!(
                migrated.iter().any(|row| row.id == id && row.enabled),
                "{id}"
            );
        }
        migrated.retain(|row| row.id != added_ids[0]);
        db.replace_exclusion_rules(&migrated).unwrap();
        assert!(!seed_preset_exclusions_if_needed(&storage).unwrap());
        assert_eq!(db.list_exclusion_rules().unwrap().len(), migrated.len());
        assert!(
            !db.list_exclusion_rules()
                .unwrap()
                .iter()
                .any(|row| row.id == added_ids[0])
        );
    }

    #[test]
    fn v2_exclusion_migration_preserves_disabled_and_deleted_rules() {
        for disable_system_pack in [false, true] {
            let temp = tempfile::TempDir::new().unwrap();
            let storage = storage(temp.path());
            let db = storage.db();
            db.set_app_setting(EXCLUSIONS_SEEDED_KEY, &serde_json::json!(true))
                .unwrap();
            db.set_app_setting(EXCLUSIONS_PRESET_VERSION_KEY, &serde_json::json!(2))
                .unwrap();
            let presets = preset_rule_packs();
            let mut original = exclusion_rules_to_records(&presets);
            let deleted = ["preset.sys.appdata_local_nvidia", "preset.dev.node_modules"];
            original.retain(|row| {
                !row.id.starts_with("preset.sys.v3.") && !deleted.contains(&row.id.as_str())
            });
            for row in &mut original {
                if row.pattern == "*.cache"
                    || (disable_system_pack && row.id.starts_with("preset.sys."))
                {
                    row.enabled = false;
                }
            }
            assert!(original.iter().any(|row| row.pattern == "*.cache"));
            db.replace_exclusion_rules(&original).unwrap();

            assert!(seed_preset_exclusions_if_needed(&storage).unwrap());
            assert_eq!(
                db.get_app_setting(EXCLUSIONS_PRESET_VERSION_KEY).unwrap(),
                Some(serde_json::json!(3))
            );
            let migrated = db.list_exclusion_rules().unwrap();
            let new_rules = presets
                .iter()
                .filter(|rule| rule.id.starts_with("preset.sys.v3."));
            assert_eq!(migrated.len(), original.len() + new_rules.clone().count());
            for row in &original {
                let actual = migrated.iter().find(|actual| actual.id == row.id).unwrap();
                assert_eq!(actual.pattern, row.pattern, "{}", row.id);
                assert_eq!(actual.enabled, row.enabled, "{}", row.id);
                assert_eq!(actual.created_at, row.created_at, "{}", row.id);
            }
            for id in deleted {
                assert!(migrated.iter().all(|row| row.id != id), "{id}");
            }
            for rule in new_rules {
                let row = migrated.iter().find(|row| row.id == rule.id).unwrap();
                assert_eq!(row.enabled, !disable_system_pack, "{}", row.id);
            }
            assert!(!seed_preset_exclusions_if_needed(&storage).unwrap());
        }
    }

    #[test]
    fn effective_exclusions_mask_runtime_caches_and_keep_adjacent_paths() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage(temp.path());
        let config = effective_exclusions(&storage, ExclusionConfig::default());
        let matcher = ExclusionMatcher::compile(&config).unwrap();
        let cache = storage.info().bucket_dir(StorageBucket::Cache);
        for path in [
            cache.join("index-mmap"),
            cache.join("thumbnails"),
            cache.join("app-icons"),
            storage.info().bucket_dir(StorageBucket::Data),
            storage.info().bucket_dir(StorageBucket::Temp),
        ] {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(
                matcher.should_exclude_dir(&path, name, false, false),
                "{name}"
            );
            assert!(
                matcher.should_exclude_file(
                    &path.join("artifact.bin"),
                    "artifact.bin",
                    "bin",
                    1,
                    false,
                    false
                ),
                "{name}"
            );
        }
        assert!(!matcher.should_exclude_dir(
            &cache.join("index-mmap-backup"),
            "index-mmap-backup",
            false,
            false
        ));
    }
}

#[cfg(test)]
mod phase_m3_mru_tests {
    use super::MruUsageCache;
    use nianova_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use std::sync::Arc;

    #[test]
    fn mru_usage_cache_reads_sqlite_once_until_invalidated() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        })
        .unwrap();

        let cache = MruUsageCache::default();
        storage
            .db()
            .record_mru_open(r"C:\alpha.exe", "alpha", "app")
            .unwrap();

        let first = cache.candidates(&storage);
        assert!(first.iter().any(|row| row.path == r"C:\alpha.exe"));

        // Second read hits memory cache and returns the exact same Arc snapshot.
        let second = cache.candidates(&storage);
        assert!(Arc::ptr_eq(&first, &second));

        // Direct SQLite write (bypassing cache invalidation) is not visible before invalidate().
        storage
            .db()
            .record_mru_open(r"C:\beta.exe", "beta", "app")
            .unwrap();
        let still_cached = cache.candidates(&storage);
        assert!(Arc::ptr_eq(&first, &still_cached));
        assert!(!still_cached.iter().any(|row| row.path == r"C:\beta.exe"));

        // After invalidate(), a fresh query picks up the new MRU record immediately.
        cache.invalidate();
        let refreshed = cache.candidates(&storage);
        assert!(refreshed.iter().any(|row| row.path == r"C:\beta.exe"));
        assert!(refreshed.iter().any(|row| row.path == r"C:\alpha.exe"));
        assert!(Arc::ptr_eq(
            &refreshed,
            &cache.candidates(&storage as &dyn AppStorage)
        ));
    }
}

#[cfg(test)]
mod idle_release_tests {
    use super::should_release_idle_memory;
    use std::time::Duration;

    #[test]
    fn should_release_idle_memory_respects_gates_and_thresholds() {
        assert!(!should_release_idle_memory(
            Some(Duration::from_secs(3600)),
            Some(0),
            true
        ));
        assert!(!should_release_idle_memory(
            Some(Duration::from_secs(3600)),
            Some(30),
            true
        ));
        assert!(!should_release_idle_memory(
            Some(Duration::from_secs(3600)),
            None,
            false
        ));
        assert!(!should_release_idle_memory(None, Some(0), false));
        assert!(!should_release_idle_memory(None, Some(30), false));

        assert!(should_release_idle_memory(
            Some(Duration::ZERO),
            Some(0),
            false
        ));
        assert!(!should_release_idle_memory(
            Some(Duration::from_millis(29_999)),
            Some(30),
            false
        ));
        assert!(should_release_idle_memory(
            Some(Duration::from_millis(30_000)),
            Some(30),
            false
        ));
        assert!(should_release_idle_memory(
            Some(Duration::from_secs(31)),
            Some(30),
            false
        ));
    }
}
