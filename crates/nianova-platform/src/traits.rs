//! Cross-platform trait boundaries implemented by OS backends.

use std::path::{Path, PathBuf};

use nianova_ext_sdk::{FileEntry, NianovaError, Result, is_windows_reserved_name};
use raw_window_handle::HasWindowHandle;

use crate::types::PhysRect;

#[derive(Clone, Debug, Default)]
pub struct DefaultSearchLocations {
    pub user_roots: Vec<PathBuf>,
    pub start_menu: Vec<PathBuf>,
    pub install_roots: Vec<PathBuf>,
    pub system_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct AppDiscoveryOptions {
    pub include_registered: bool,
    pub start_menu: Vec<PathBuf>,
    pub install_roots: Vec<PathBuf>,
    pub system_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinAppScope {
    InstalledApps,
    SystemTools,
}

#[derive(Clone, Debug)]
pub enum DiscoveredAppTarget {
    File(FileEntry),
    Shell { aumid: String, display_name: String },
}

#[derive(Clone, Debug)]
pub struct AppLaunchTarget {
    pub path: PathBuf,
    pub resolved_path: Option<PathBuf>,
    pub activity_ts: i64,
    /// Arguments known to use the executable's default working directory.
    pub arguments: Option<String>,
    pub size_bytes: u64,
    pub is_hidden: bool,
    pub is_system: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AppDiscoverySource {
    StartMenu(PathBuf),
    Install(PathBuf),
    System(PathBuf),
    Registry,
    AppsFolder,
}

#[derive(Clone, Debug)]
pub struct AppDiscoveryBatch {
    pub source: AppDiscoverySource,
    pub entries: Vec<DiscoveredApp>,
    pub complete: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveredApp {
    pub target: DiscoveredAppTarget,
    pub scope: BuiltinAppScope,
    pub root: PathBuf,
    pub launch_target: Option<AppLaunchTarget>,
    pub activity_ts: i64,
}
impl AppLaunchTarget {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.path.as_path()).chain(self.resolved_path.as_deref())
    }
}

impl DiscoveredApp {
    pub fn identity(&self) -> String {
        match &self.target {
            DiscoveredAppTarget::File(entry) => {
                format!("file:{}", app_path_key(Path::new(&entry.path)))
            }
            DiscoveredAppTarget::Shell { aumid, .. } => {
                format!("shell:{}", aumid.to_ascii_lowercase())
            }
        }
    }

    pub fn file(&self) -> Option<&FileEntry> {
        match &self.target {
            DiscoveredAppTarget::File(entry) => Some(entry),
            DiscoveredAppTarget::Shell { .. } => None,
        }
    }
}

fn app_path_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        crate::volumes::normal_drive_path(path)
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase()
    }
    #[cfg(not(windows))]
    path.to_string_lossy().into_owned()
}

/// Projects independently refreshed sources into a single launcher catalog.
pub fn merge_app_discovery(batches: &[AppDiscoveryBatch]) -> Vec<DiscoveredApp> {
    use std::collections::HashSet;

    let mut shortcuts = HashSet::new();
    let mut bare_executables = HashSet::new();
    for app in batches.iter().flat_map(|batch| &batch.entries) {
        let Some(file) = app.file() else { continue };
        if file.extension == "exe" {
            bare_executables.insert(app_path_key(Path::new(&file.path)));
        } else if file.extension == "lnk"
            && let Some(target) = &app.launch_target
            && let Some(arguments) = &target.arguments
        {
            shortcuts.extend(
                target
                    .paths()
                    .map(|path| (app_path_key(path), arguments.as_str())),
            );
        }
    }
    let mut seen = HashSet::new();
    let mut apps: Vec<_> = batches
        .iter()
        .flat_map(|batch| &batch.entries)
        .filter(|app| {
            let redundant = match &app.target {
                DiscoveredAppTarget::File(entry) if entry.extension == "exe" => {
                    shortcuts.contains(&(app_path_key(Path::new(&entry.path)), ""))
                }
                DiscoveredAppTarget::Shell { .. } => {
                    app.launch_target.as_ref().is_some_and(|target| {
                        target.arguments.as_deref().is_some_and(|arguments| {
                            target.paths().map(app_path_key).any(|path| {
                                (arguments.is_empty() && bare_executables.contains(&path))
                                    || shortcuts.contains(&(path, arguments))
                            })
                        })
                    })
                }
                _ => false,
            };
            !redundant && seen.insert(app.identity())
        })
        .cloned()
        .collect();
    apps.sort_by_cached_key(|app| match &app.target {
        DiscoveredAppTarget::File(entry) => (entry.name.to_lowercase(), app.identity()),
        DiscoveredAppTarget::Shell { display_name, .. } => {
            (display_name.to_lowercase(), app.identity())
        }
    });
    for (idx, app) in apps.iter_mut().enumerate() {
        if let DiscoveredAppTarget::File(entry) = &mut app.target {
            entry.id = idx as u64 + 1;
        }
    }
    apps
}

pub struct AppDiscoveryPath<'a> {
    pub path: &'a Path,
    pub metadata: &'a std::fs::Metadata,
    pub is_root: bool,
}

impl AppDiscoveryPath<'_> {
    pub fn attributes(&self) -> (bool, bool) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
            };
            let attributes = self.metadata.file_attributes();
            (
                attributes & FILE_ATTRIBUTE_HIDDEN != 0,
                attributes & FILE_ATTRIBUTE_SYSTEM != 0,
            )
        }
        #[cfg(not(windows))]
        (
            self.path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.')),
            false,
        )
    }
}

/// Resolves OS-standard base directories without appending product names.
pub trait AppDirsBackend: Send + Sync {
    /// Returns the user-scoped base data directory (e.g. `%LOCALAPPDATA%` on Windows).
    fn user_data_base_dir(&self) -> Option<PathBuf>;

    /// Returns the machine-scoped base data directory (e.g. `%ProgramData%` on Windows).
    fn machine_data_base_dir(&self) -> Option<PathBuf>;

    /// Returns default user directories to seed file indexing on first run.
    fn default_index_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn default_search_locations(&self) -> DefaultSearchLocations {
        DefaultSearchLocations {
            user_roots: self.default_index_roots(),
            ..Default::default()
        }
    }
}

/// Native window corner rounding preference (Windows 11 DWM `DWM_WINDOW_CORNER_PREFERENCE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCornerStyle {
    Default,
    Round,
    RoundSmall,
    DoNotRound,
}

/// Low-level window positioning, z-order, DPI, and process-memory hooks.
pub trait PlatformWindowShim {
    /// Extracts a platform-native window handle integer (HWND on Windows).
    fn extract_hwnd(window: &impl HasWindowHandle) -> Option<isize>;

    /// Returns `(is_topmost, is_toolwindow)` extended style flags for `hwnd`.
    fn read_ex_style_flags(hwnd: isize) -> (bool, bool);

    /// Moves and resizes `hwnd` in physical pixels without activating it.
    fn set_window_bounds_phys(hwnd: isize, rect: PhysRect, ensure_topmost: bool) -> bool;

    /// Moves and resizes `hwnd` to exact physical bounds, retrying across `WM_DPICHANGED`.
    fn set_window_bounds_phys_exact(hwnd: isize, rect: PhysRect, ensure_topmost: bool) -> bool {
        Self::set_window_bounds_phys(hwnd, rect, ensure_topmost)
    }

    /// Returns the outer window rectangle in physical pixels.
    fn get_window_rect_phys(hwnd: isize) -> Option<PhysRect>;

    /// Places a window so its drawable client rectangle matches physical pixels.
    fn set_client_bounds_phys(_hwnd: isize, _rect: PhysRect, _dpi: u32) -> bool {
        false
    }

    /// Shows and focuses the window without injecting synthetic modifier keystrokes.
    fn force_foreground(hwnd: isize) -> bool;

    /// Hides the window.
    fn hide_window(hwnd: isize);

    /// Returns whether a live native window has its visible state set.
    fn is_window_visible(_hwnd: isize) -> bool {
        false
    }

    /// Restores visibility without changing the active window.
    fn show_window_without_activation(_hwnd: isize) -> bool {
        false
    }

    /// Excludes or re-includes a top-level window from OS desktop capture without hiding it on
    /// screen (e.g. `WDA_EXCLUDEFROMCAPTURE` on Windows 10 2004+). Returns `false` when unsupported.
    fn set_window_excluded_from_capture(_hwnd: isize, _excluded: bool) -> bool {
        false
    }

    /// Applies a native window corner preference via DWM. Returns `false` when unsupported
    /// (e.g. Windows 10 or an invalid `hwnd`) so callers can fall back gracefully.
    fn set_window_corner_style(_hwnd: isize, _style: WindowCornerStyle) -> bool {
        false
    }

    /// Returns the effective DPI for `hwnd`, defaulting to `96`.
    fn dpi_for_window(hwnd: isize) -> u32;

    /// Returns `(work_area, effective_dpi)` for the monitor nearest `hwnd`.
    fn monitor_work_area_and_dpi_for_hwnd(hwnd: isize) -> (PhysRect, u32);

    /// Returns `(work_area, effective_dpi)` for the monitor nearest physical point `(x, y)`.
    fn monitor_work_area_and_dpi_for_point(x: i32, y: i32) -> (PhysRect, u32);

    /// Returns `(work_area, effective_dpi)` for the monitor under the current cursor or foreground window.
    fn monitor_work_area_and_dpi_for_cursor() -> (PhysRect, u32) {
        Self::monitor_work_area_and_dpi_for_point(0, 0)
    }

    /// Returns the current cursor position in physical virtual-desktop pixels, if available.
    fn cursor_position_phys() -> Option<(i32, i32)> {
        None
    }

    /// Returns the native monitor ID matching GPUI's `DisplayId` for physical point `(x, y)`.
    fn monitor_id_for_point(_x: i32, _y: i32) -> Option<u64> {
        None
    }

    /// Returns the primary monitor work area in physical pixels.
    fn primary_work_area() -> PhysRect;

    /// Returns the current process working set size in MiB, if supported.
    fn working_set_mb() -> Option<f64>;

    /// Applies the executable's embedded icon resource (`ID = 1`) as both big and small window icons.
    fn set_window_icon_from_exe(_hwnd: isize) {}
}

/// Shell-level file operations and installed application discovery.
pub trait FileOpsBackend: Send + Sync {
    /// Opens `path` with the OS default handler.
    fn open_path(&self, path: &Path) -> Result<()>;

    /// Opens the system file manager with `path` selected.
    fn reveal_in_explorer(&self, path: &Path) -> Result<()>;

    /// Moves `path` to the OS recycle bin / trash.
    fn move_to_trash(&self, path: &Path) -> Result<()>;

    /// Renames `path` within its parent directory to `new_name` and returns the new path.
    fn rename_path(&self, path: &Path, new_name: &str) -> Result<PathBuf>;

    /// Discovers user-launchable installed applications.
    fn discover_installed_apps(&self) -> Vec<FileEntry>;

    fn discover_apps_filtered(
        &self,
        options: &AppDiscoveryOptions,
        _permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
    ) -> Vec<DiscoveredApp> {
        self.discover_apps(options)
    }

    fn discover_app_batches(
        &self,
        options: &AppDiscoveryOptions,
        permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
    ) -> Vec<AppDiscoveryBatch> {
        vec![AppDiscoveryBatch {
            source: AppDiscoverySource::Registry,
            entries: self.discover_apps_filtered(options, permit),
            complete: true,
        }]
    }

    fn launch_shell_app(&self, _aumid: &str) -> Result<()> {
        Err(NianovaError::Platform("当前平台不支持启动此应用".into()))
    }

    fn discover_apps(&self, _options: &AppDiscoveryOptions) -> Vec<DiscoveredApp> {
        Vec::new()
    }
}

/// Extracts OS thumbnails and shell icons as PNG bytes.
pub trait ThumbnailProvider: Send + Sync {
    /// Returns PNG-encoded thumbnail bytes capped at `size_px`, or `Ok(None)` if unavailable.
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>>;

    /// Extracts the OS shell icon for `path` as PNG bytes capped at `size_px`, or `Ok(None)` if unavailable.
    fn file_icon_png(&self, _path: &Path, _size_px: u32) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Extracts the OS shell icon for a platform application identifier (e.g. Windows AUMID)
    /// as PNG bytes capped at `size_px`, or `Ok(None)` if unavailable.
    fn shell_app_icon_png(&self, _aumid: &str, _size_px: u32) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

/// Cross-platform clipboard content representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files(Vec<PathBuf>),
}

/// Result of inspecting the system clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardReadOutcome {
    Empty,
    SensitiveSkipped,
    Unsupported,
    Content {
        payload: ClipboardPayload,
        sequence: u32,
    },
}

/// Drop-guard that stops and joins the background clipboard listener thread.
pub struct ClipboardListenerGuard {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl ClipboardListenerGuard {
    pub(crate) fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            stop: Some(Box::new(stop)),
        }
    }
}

impl Drop for ClipboardListenerGuard {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

/// Cross-platform clipboard access, change monitoring, and optional paste synthesis.
pub trait ClipboardBackend: Send + Sync {
    /// Returns the OS clipboard change sequence number (or `0` if unsupported).
    fn sequence_number(&self) -> u32;

    /// Reads the current clipboard content while respecting OS sensitive-content markers.
    fn read(&self) -> Result<ClipboardReadOutcome>;

    /// Writes `payload` to the system clipboard and returns the OS sequence number after closing.
    fn write(&self, payload: &ClipboardPayload) -> Result<u32>;

    /// Returns the currently focused window handle integer, if available.
    fn foreground_window(&self) -> Option<isize>;

    /// Attempts to focus `target_hwnd` (if provided) and synthesize a paste shortcut.
    ///
    /// Returns `Ok(false)` when blocked by privilege isolation, focus rules, or platform limits.
    fn paste_to_window(&self, target_hwnd: Option<isize>) -> Result<bool>;

    /// Starts a dedicated OS listener that invokes `on_change(sequence)` on clipboard updates.
    fn start_listener(
        &self,
        on_change: Box<dyn Fn(u32) + Send + Sync>,
    ) -> Result<ClipboardListenerGuard>;
}

/// Drop-guard holding an OS single-instance lock scoped to a normalized data root path.
pub struct SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    _inner: crate::windows::WindowsSingleInstance,
    #[cfg(target_os = "macos")]
    _inner: crate::macos::MacosSingleInstance,
    #[cfg(target_os = "linux")]
    _inner: crate::linux::LinuxSingleInstance,
}

impl SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    pub(crate) fn new(inner: crate::windows::WindowsSingleInstance) -> Self {
        Self { _inner: inner }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn new(inner: crate::macos::MacosSingleInstance) -> Self {
        Self { _inner: inner }
    }

    /// Drops the OS single-instance lock.
    #[cfg(target_os = "linux")]
    pub(crate) fn new(inner: crate::linux::LinuxSingleInstance) -> Self {
        Self { _inner: inner }
    }
}

/// Registry installation scope of an installed Nianova copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InstalledScope {
    User,
    System,
}

impl InstalledScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }
}

/// Metadata detected for an installed copy of Nianova.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledAppInfo {
    pub scope: InstalledScope,
    pub install_dir: PathBuf,
    pub indexd_service_in_dir: bool,
}

/// Validates a target filename passed to [`FileOpsBackend::rename_path`].
///
/// Permits spaces and Unicode names while rejecting empty strings, `.`/`..`,
/// path separators, `:`, Windows-illegal characters, control characters,
/// trailing dots/spaces, and Windows reserved device names.
pub(crate) fn validate_new_file_name(new_name: &str) -> Result<&str> {
    if new_name.is_empty() || new_name.trim().is_empty() {
        return Err(NianovaError::InvalidInput(
            "new file name cannot be empty".into(),
        ));
    }
    if new_name == "." || new_name == ".." {
        return Err(NianovaError::InvalidInput(format!(
            "new file name cannot be '.' or '..': {new_name:?}"
        )));
    }
    if new_name.ends_with('.') || new_name.ends_with(' ') {
        return Err(NianovaError::InvalidInput(format!(
            "new file name cannot end with '.' or space: {new_name:?}"
        )));
    }
    for ch in new_name.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
            return Err(NianovaError::InvalidInput(format!(
                "new file name contains forbidden character {ch:?}: {new_name:?}"
            )));
        }
    }
    if is_windows_reserved_name(new_name) {
        return Err(NianovaError::InvalidInput(format!(
            "new file name uses Windows reserved device name: {new_name:?}"
        )));
    }
    Ok(new_name)
}
