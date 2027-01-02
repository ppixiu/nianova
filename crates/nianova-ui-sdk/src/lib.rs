//! UI contribution contracts allowing plugins to supply custom settings panels,
//! interactive preview widgets, and standalone windows without coupling to `nianova-ui`.
//!
//! `nianova-ext-sdk` remains strictly zero-UI-dependency; plugins that need custom GPUI views
//! depend on this crate behind an optional Cargo feature (e.g. `ui-gpui`) and reuse
//! [`design`] (`nianova-design`) so all screens stay visually unified across all 6 Material 3 themes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{AnyElement, AnyWindowHandle, App, Bounds, DisplayId, Global, Pixels, Task, Window};
pub use nianova_design as design;
use nianova_ext_sdk::{
    ExtensionStorage, FileEntry, HostClipboard, HostFileExporter, HostNotifier, NianovaError,
    Result, ScreenMonitor, ScreenRect, validate_namespaced_id,
};

/// Callback notifying the host that a plugin updated its own persisted settings.
pub type SettingsChangedCallback = Arc<dyn Fn(&mut App) + Send + Sync>;

/// Restores still-open windows after a desktop snapshot has been taken or cancelled.
pub type RestoreCaptureWindows = Box<dyn FnOnce(&mut App) -> Task<()> + Send>;

/// Owns a native capture outline on the UI thread. Dropping it closes the outline.
pub struct CaptureBorder(Option<Box<dyn FnOnce()>>);

impl CaptureBorder {
    pub fn new(close: impl FnOnce() + 'static) -> Self {
        Self(Some(Box::new(close)))
    }
}

impl Drop for CaptureBorder {
    fn drop(&mut self) {
        if let Some(close) = self.0.take() {
            close();
        }
    }
}

#[derive(Default)]
struct DesktopCaptureWindowHiding(usize);
impl Global for DesktopCaptureWindowHiding {}

/// Tracks a host-initiated native hide, including its queued activation events.
/// The host pairs each start with an end once those events have been delivered.
pub fn set_desktop_capture_window_hiding(cx: &mut App, hiding: bool) {
    if hiding {
        cx.default_global::<DesktopCaptureWindowHiding>().0 += 1;
    } else if cx.try_global::<DesktopCaptureWindowHiding>().is_some() {
        let depth = &mut cx.global_mut::<DesktopCaptureWindowHiding>().0;
        *depth -= 1;
        if *depth == 0 {
            cx.remove_global::<DesktopCaptureWindowHiding>();
        }
    }
}

/// Distinguishes capture's transient native hide from an ordinary loss of focus.
pub fn is_hiding_windows_for_desktop_capture(cx: &App) -> bool {
    cx.try_global::<DesktopCaptureWindowHiding>().is_some()
}

/// Returns the suggested PNG filename for the current local time.
pub fn default_capture_png_filename() -> String {
    format_capture_png_filename(chrono::Local::now().naive_local())
}

/// Formats a local wall-clock time as the suggested capture filename.
pub fn format_capture_png_filename(datetime: chrono::NaiveDateTime) -> String {
    datetime.format("nianova-%Y%m%d-%H%M%S.png").to_string()
}

/// Prompts for a PNG destination and writes to the exact path the user confirms.
/// Returns false when the dialog is cancelled.
pub fn prompt_save_png(
    exporter: Arc<dyn HostFileExporter>,
    png: Arc<[u8]>,
    cx: &mut App,
) -> Task<Result<bool>> {
    let filename = default_capture_png_filename();
    let picked = cx.prompt_for_new_path(Path::new(""), Some(&filename));
    cx.background_executor().spawn(async move {
        let path = picked
            .await
            .map_err(|err| NianovaError::Platform(format!("无法取得保存位置：{err}")))?
            .map_err(|err| NianovaError::Platform(format!("无法打开保存对话框：{err}")))?;
        save_selected_png(exporter.as_ref(), &png, path)
    })
}

fn save_selected_png(
    exporter: &dyn HostFileExporter,
    png: &[u8],
    path: Option<PathBuf>,
) -> Result<bool> {
    let Some(path) = path else { return Ok(false) };
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        return Err(NianovaError::InvalidInput(
            "请选择以 .png 结尾的文件名".into(),
        ));
    }
    exporter.write_export(&path, png)?;
    Ok(true)
}

#[cfg(test)]
mod save_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn capture_filename_zero_pads_local_time_across_leap_day() {
        for (day, h, m, s, expected) in [
            (28, 23, 59, 59, "nianova-20240228-235959.png"),
            (29, 0, 0, 0, "nianova-20240229-000000.png"),
            (29, 1, 2, 3, "nianova-20240229-010203.png"),
        ] {
            let time = chrono::NaiveDate::from_ymd_opt(2024, 2, day)
                .unwrap()
                .and_hms_opt(h, m, s)
                .unwrap();
            assert_eq!(format_capture_png_filename(time), expected);
        }
    }

    #[test]
    fn default_capture_filename_uses_the_local_clock() {
        let before = chrono::Local::now().naive_local();
        let filename = default_capture_png_filename();
        let after = chrono::Local::now().naive_local();
        let timestamp = filename
            .strip_prefix("nianova-")
            .and_then(|name| name.strip_suffix(".png"))
            .unwrap();
        assert_eq!(timestamp.len(), 15);
        for (index, byte) in timestamp.bytes().enumerate() {
            assert!(if index == 8 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            });
        }
        let parsed = chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%d-%H%M%S").unwrap();
        assert!(
            (before.and_utc().timestamp()..=after.and_utc().timestamp())
                .contains(&parsed.and_utc().timestamp())
        );
    }

    #[test]
    fn cancelled_png_picker_writes_nothing() {
        struct RecordingWriter(AtomicUsize);

        impl HostFileExporter for RecordingWriter {
            fn write_export(&self, path: &Path, bytes: &[u8]) -> Result<()> {
                assert_eq!(path, Path::new("保存.PNG"));
                assert_eq!(bytes, b"sample PNG");
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let writer = RecordingWriter(AtomicUsize::new(0));
        assert!(!save_selected_png(&writer, b"sample PNG", None).unwrap());
        assert_eq!(writer.0.load(Ordering::Relaxed), 0);
        for name in ["保存.jpg", "保存", "保存.png.exe"] {
            assert!(matches!(
                save_selected_png(&writer, b"sample PNG", Some(PathBuf::from(name))),
                Err(NianovaError::InvalidInput(_))
            ));
        }
        assert_eq!(writer.0.load(Ordering::Relaxed), 0);
        assert!(
            save_selected_png(&writer, b"sample PNG", Some(PathBuf::from("保存.PNG"))).unwrap()
        );
        assert_eq!(writer.0.load(Ordering::Relaxed), 1);
    }
}

/// Scoped host context passed to a plugin's custom [`SettingsPanelFactory`].
#[derive(Clone)]
pub struct ExtensionUiContext {
    pub extension_id: String,
    pub storage: Arc<dyn ExtensionStorage>,
    pub clipboard: Option<Arc<dyn HostClipboard>>,
    pub notifier: Option<Arc<dyn HostNotifier>>,
    notify_settings_changed: SettingsChangedCallback,
}

impl ExtensionUiContext {
    /// Creates a new scoped UI context for `extension_id`.
    pub fn new(
        extension_id: impl Into<String>,
        storage: Arc<dyn ExtensionStorage>,
        clipboard: Option<Arc<dyn HostClipboard>>,
        notifier: Option<Arc<dyn HostNotifier>>,
        notify_settings_changed: SettingsChangedCallback,
    ) -> Self {
        Self {
            extension_id: extension_id.into(),
            storage,
            clipboard,
            notifier,
            notify_settings_changed,
        }
    }

    /// Notifies the domain extension and host views that this plugin's settings changed.
    pub fn notify_settings_changed(&self, cx: &mut App) {
        (self.notify_settings_changed)(cx);
    }
}

/// Plugin-owned custom settings panel rendered inside its settings module card.
///
/// When registered, the settings host mounts this panel directly instead of generating
/// a form from declarative `SettingField` definitions.
pub trait SettingsPanelFactory: Send + Sync {
    fn extension_id(&self) -> &str;
    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

/// Lightweight metadata describing a registered custom [`PreviewViewFactory`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPreviewViewInfo {
    pub id: String,
    pub extension_id: String,
    pub extension_name: String,
    pub priority: i32,
    pub supported_extensions: Vec<String>,
}

fn preview_view_info(factory: &dyn PreviewViewFactory) -> UiPreviewViewInfo {
    UiPreviewViewInfo {
        id: factory.id().to_owned(),
        extension_id: factory.extension_id().to_owned(),
        extension_name: factory.extension_name().to_owned(),
        priority: factory.priority(),
        supported_extensions: factory.supported_extensions(),
    }
}

/// Plugin-owned custom interactive preview widget rendered inside the preview pane.
///
/// Intended for complex formats (PDF, spreadsheets, media players, etc.) where static
/// `PreviewContent` data is insufficient. Higher specificity and [`Self::priority`] win when
/// multiple factories match.
pub trait PreviewViewFactory: Send + Sync {
    fn id(&self) -> &str;
    fn extension_id(&self) -> &str;
    fn extension_name(&self) -> &str {
        self.extension_id()
    }
    fn priority(&self) -> i32 {
        0
    }
    fn supports(&self, entry: &FileEntry) -> bool;
    fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
        self.supports(entry).then_some(10)
    }
    fn supported_extensions(&self) -> Vec<String> {
        Vec::new()
    }
    fn render_preview(&self, entry: &FileEntry, window: &mut Window, cx: &mut App) -> AnyElement;
}

/// Monitor work-area bounds in logical pixels paired with the monitor's effective DPI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowAnchorRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub dpi: u32,
}

/// Resolved popup placement for standalone plugin windows across mixed-DPI monitors.
#[derive(Clone, Copy, Debug)]
pub struct PopupWindowPlacement {
    pub logical_bounds: Bounds<Pixels>,
    pub display_id: Option<DisplayId>,
    pub physical_bounds: ScreenRect,
}

/// OS-agnostic native window corner preference for standalone plugin windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCornerPreference {
    Default,
    Round,
    RoundSmall,
    DoNotRound,
}

/// OS-agnostic host window helpers supplied to standalone plugin windows.
pub trait HostWindowActions: Send + Sync {
    /// Returns the work-area bounds and effective DPI of the active target monitor, if available.
    fn active_monitor_bounds(&self) -> Option<WindowAnchorRect>;

    /// Computes a cursor-anchored popup placement on the monitor currently under the pointer,
    /// flipping/clamping against screen work-area edges so the window stays completely visible.
    fn cursor_popup_placement(
        &self,
        _width_dp: f32,
        _height_dp: f32,
        _cx: &App,
    ) -> Option<PopupWindowPlacement> {
        None
    }

    /// Places `window` at exact `physical_bounds` (converging across mixed-DPI transitions)
    /// and focuses it using the host platform's safe focus path outside GPUI borrows.
    fn place_and_focus_window(
        &self,
        window: &Window,
        _physical_bounds: ScreenRect,
        _ensure_topmost: bool,
        cx: &mut App,
    ) {
        self.force_foreground_window(window, cx);
    }

    /// Brings `window` to the foreground using the host platform's safe focus path.
    ///
    /// Host implementations defer native focus operations outside GPUI borrows (via `cx.spawn`),
    /// so callers may safely invoke this from window creation or update callbacks.
    fn force_foreground_window(&self, _window: &Window, _cx: &mut App) {}

    /// Maps `rect` to the closest GPUI [`DisplayId`] known to `cx`, if available.
    fn display_id_for_rect(&self, _rect: &WindowAnchorRect, _cx: &App) -> Option<DisplayId> {
        None
    }

    /// Hides the application's visible windows. Await this before reading desktop pixels.
    fn hide_for_desktop_capture(&self, _cx: &mut App) -> Task<Result<RestoreCaptureWindows>> {
        Task::ready(Ok(Box::new(|_| Task::ready(()))))
    }

    /// Applies a native window corner preference. Returns `false` when unsupported by the OS.
    fn apply_window_corner_preference(
        &self,
        _window: &Window,
        _style: WindowCornerPreference,
        _cx: &App,
    ) -> bool {
        false
    }

    fn set_window_excluded_from_capture(
        &self,
        _window: &Window,
        _excluded: bool,
        _cx: &mut App,
    ) -> bool {
        false
    }

    fn set_window_click_through(
        &self,
        _window: &Window,
        _click_through: bool,
        _cx: &mut App,
    ) -> bool {
        false
    }

    /// Resolves the exact GPUI display for a platform snapshot monitor, without nearest-display fallback.
    fn capture_display_id(&self, _monitor: ScreenMonitor, _cx: &App) -> Option<DisplayId> {
        None
    }

    /// Places a capture surface at the snapshot's exact physical client bounds and ensures it is visible.
    fn show_capture_surface(
        &self,
        _window: AnyWindowHandle,
        _monitor: ScreenMonitor,
        _focus: bool,
        _cx: &mut App,
    ) -> Task<Result<()>> {
        Task::ready(Err(NianovaError::Platform("宿主不支持捕获遮罩定位".into())))
    }

    /// Shows a long-capture control or result window at physical client bounds.
    /// A control that overlaps `capture_region` requires verified capture exclusion.
    fn show_long_capture_surface(
        &self,
        window: AnyWindowHandle,
        monitor: ScreenMonitor,
        capture_region: Option<ScreenRect>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if capture_region.is_some() {
            return Task::ready(Err(NianovaError::Platform(
                "宿主不支持验证长截图控制栏的捕获隔离".into(),
            )));
        }
        self.show_capture_surface(window, monitor, true, cx)
    }

    /// Temporarily hides only the given overlay windows. The caller can restore them on failure.
    fn hide_capture_overlays(
        &self,
        _windows: Vec<AnyWindowHandle>,
        _control: AnyWindowHandle,
        _cx: &mut App,
    ) -> Task<Result<RestoreCaptureWindows>> {
        Task::ready(Err(NianovaError::Platform("宿主不支持暂隐截图遮罩".into())))
    }

    /// Shows a click-through outline outside the selected physical pixels.
    fn show_capture_border(
        &self,
        _monitor: ScreenMonitor,
        _region: ScreenRect,
    ) -> Result<Option<CaptureBorder>> {
        Ok(None)
    }
}

/// Scoped host context passed to [`WindowSlotFactory::open_with_context`].
#[derive(Clone)]
pub struct WindowSlotContext {
    pub ui: ExtensionUiContext,
    pub window_actions: Arc<dyn HostWindowActions>,
    pub allow_blur_hide: bool,
    pub hotkey_hint: Option<String>,
}

impl WindowSlotContext {
    /// Creates a new standalone window slot context.
    pub fn new(
        ui: ExtensionUiContext,
        window_actions: Arc<dyn HostWindowActions>,
        allow_blur_hide: bool,
    ) -> Self {
        Self {
            ui,
            window_actions,
            allow_blur_hide,
            hotkey_hint: None,
        }
    }

    /// Attaches the currently bound global hotkey display label for the launched command.
    pub fn with_hotkey_hint(mut self, hotkey_hint: Option<String>) -> Self {
        self.hotkey_hint = hotkey_hint;
        self
    }

    /// Returns the currently bound global hotkey display label, if any.
    pub fn hotkey_hint(&self) -> Option<&str> {
        self.hotkey_hint.as_deref()
    }
}

/// Plugin-owned standalone window launcher bound to a command ID.
///
/// Used by plugins that manage dedicated surfaces (e.g. clipboard panel, screenshot
/// overlay, pinned windows) without adding view code to `nianova-ui`.
pub trait WindowSlotFactory: Send + Sync {
    fn command_id(&self) -> &str;
    fn extension_id(&self) -> &str;
    fn open(&self, payload: Option<&str>, cx: &mut App) -> Result<()>;

    /// Whether this entry point needs a payload and must be skipped by the generic UI smoke run.
    fn requires_payload(&self) -> bool {
        false
    }

    /// Opens the standalone window with scoped host UI context and window helpers.
    ///
    /// Defaults to [`Self::open`] for backward compatibility with existing factories.
    fn open_with_context(
        &self,
        payload: Option<&str>,
        _ctx: &WindowSlotContext,
        cx: &mut App,
    ) -> Result<()> {
        self.open(payload, cx)
    }

    /// Closes this factory's standalone window, if open.
    ///
    /// Defaults to a no-op for backward compatibility.
    fn close_window(&self, _cx: &mut App) {}
}

/// Registry holding optional UI factories contributed by plugins.
#[derive(Default)]
pub struct UiContributionRegistry {
    settings_panels: BTreeMap<String, Arc<dyn SettingsPanelFactory>>,
    preview_views: BTreeMap<String, Arc<dyn PreviewViewFactory>>,
    window_factories: BTreeMap<String, Arc<dyn WindowSlotFactory>>,
}

impl UiContributionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_settings_panel(
        &mut self,
        factory: Arc<dyn SettingsPanelFactory>,
    ) -> Result<()> {
        let ext_id = factory.extension_id().to_owned();
        validate_namespaced_id(&ext_id)?;
        if self.settings_panels.contains_key(&ext_id) {
            return Err(NianovaError::AlreadyRegistered(format!(
                "settings panel {ext_id}"
            )));
        }
        self.settings_panels.insert(ext_id, factory);
        Ok(())
    }

    pub fn register_preview_view(&mut self, factory: Arc<dyn PreviewViewFactory>) -> Result<()> {
        let id = factory.id().to_owned();
        validate_namespaced_id(&id)?;
        validate_namespaced_id(factory.extension_id())?;
        if self.preview_views.contains_key(&id) {
            return Err(NianovaError::AlreadyRegistered(format!(
                "preview view {id}"
            )));
        }
        self.preview_views.insert(id, factory);
        Ok(())
    }

    pub fn register_window_factory(&mut self, factory: Arc<dyn WindowSlotFactory>) -> Result<()> {
        let cmd_id = factory.command_id().to_owned();
        validate_namespaced_id(&cmd_id)?;
        validate_namespaced_id(factory.extension_id())?;
        if self.window_factories.contains_key(&cmd_id) {
            return Err(NianovaError::AlreadyRegistered(format!(
                "window factory {cmd_id}"
            )));
        }
        self.window_factories.insert(cmd_id, factory);
        Ok(())
    }

    /// Removes all UI contributions owned by `ext_id`.
    pub fn remove_by_extension(&mut self, ext_id: &str) {
        self.settings_panels.remove(ext_id);
        self.preview_views.retain(|_, f| f.extension_id() != ext_id);
        self.window_factories
            .retain(|_, f| f.extension_id() != ext_id);
    }

    /// Returns the custom settings panel factory registered for `ext_id`, if any.
    pub fn settings_panel_for(&self, ext_id: &str) -> Option<Arc<dyn SettingsPanelFactory>> {
        self.settings_panels.get(ext_id).cloned()
    }

    /// Returns the highest-specificity (then highest-priority, then lowest ID) custom preview
    /// widget matching `entry` whose owner passes `is_active`.
    pub fn preview_view_for<F>(
        &self,
        entry: &FileEntry,
        is_active: F,
    ) -> Option<Arc<dyn PreviewViewFactory>>
    where
        F: Fn(&str) -> bool,
    {
        self.preview_views
            .values()
            .filter_map(|f| {
                if !is_active(f.extension_id()) {
                    return None;
                }
                let specificity = f.supports_specificity(entry)?;
                Some((specificity, f))
            })
            .max_by(|(spec_a, a), (spec_b, b)| {
                spec_a
                    .cmp(spec_b)
                    .then_with(|| a.priority().cmp(&b.priority()))
                    .then_with(|| b.id().cmp(a.id()))
            })
            .map(|(_, f)| Arc::clone(f))
    }

    /// Returns a custom preview view factory by exact `id`, if registered.
    pub fn preview_view_by_id(&self, id: &str) -> Option<Arc<dyn PreviewViewFactory>> {
        self.preview_views.get(id).cloned()
    }

    /// Returns lightweight metadata for all registered custom preview views whose owner passes
    /// `is_active`, ordered by descending priority then ascending ID.
    pub fn preview_views_info<F: Fn(&str) -> bool>(&self, is_active: F) -> Vec<UiPreviewViewInfo> {
        let mut items: Vec<UiPreviewViewInfo> = self
            .preview_views
            .values()
            .filter(|f| is_active(f.extension_id()))
            .map(|f| preview_view_info(f.as_ref()))
            .collect();
        items.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
        items
    }

    /// Returns all active custom preview views matching `entry` paired with their specificity,
    /// ordered by descending specificity, descending priority, then ascending ID.
    pub fn matching_preview_views<F: Fn(&str) -> bool>(
        &self,
        entry: &FileEntry,
        is_active: F,
    ) -> Vec<(UiPreviewViewInfo, u8)> {
        let mut matches: Vec<(UiPreviewViewInfo, u8)> = self
            .preview_views
            .values()
            .filter_map(|f| {
                if !is_active(f.extension_id()) {
                    return None;
                }
                let specificity = f.supports_specificity(entry)?;
                Some((preview_view_info(f.as_ref()), specificity))
            })
            .collect();
        matches.sort_by(|(info_a, spec_a), (info_b, spec_b)| {
            spec_b
                .cmp(spec_a)
                .then_with(|| info_b.priority.cmp(&info_a.priority))
                .then_with(|| info_a.id.cmp(&info_b.id))
        });
        matches
    }

    /// Returns the standalone window launcher registered for `command_id`, if any.
    pub fn window_factory_for(&self, command_id: &str) -> Option<Arc<dyn WindowSlotFactory>> {
        self.window_factories.get(command_id).cloned()
    }

    /// Returns a sorted list of standalone window command IDs owned by `ext_id`.
    pub fn window_commands_for(&self, ext_id: &str) -> Vec<String> {
        self.window_factories
            .iter()
            .filter(|(_, f)| f.extension_id() == ext_id)
            .map(|(cmd_id, _)| cmd_id.clone())
            .collect()
    }

    /// Returns all standalone window launchers owned by `ext_id`, ordered by ascending command ID.
    pub fn window_factories_for(&self, ext_id: &str) -> Vec<Arc<dyn WindowSlotFactory>> {
        self.window_factories
            .values()
            .filter(|f| f.extension_id() == ext_id)
            .cloned()
            .collect()
    }

    /// Returns all registered standalone window launchers ordered by ascending command ID.
    pub fn all_window_factories(&self) -> Vec<Arc<dyn WindowSlotFactory>> {
        self.window_factories.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{IntoElement as _, div};
    use nianova_ext_sdk::FileCategory;

    use super::*;

    struct DummySettings(&'static str);
    impl SettingsPanelFactory for DummySettings {
        fn extension_id(&self) -> &str {
            self.0
        }
        fn render_panel(
            &self,
            _ctx: &ExtensionUiContext,
            _window: &mut Window,
            _cx: &mut App,
        ) -> AnyElement {
            div().into_any_element()
        }
    }

    struct DummyPreview {
        id: &'static str,
        ext_id: &'static str,
        ext_name: Option<&'static str>,
        priority: i32,
        ext: &'static str,
        specificity: Option<u8>,
        supported_exts: &'static [&'static str],
    }
    impl PreviewViewFactory for DummyPreview {
        fn id(&self) -> &str {
            self.id
        }
        fn extension_id(&self) -> &str {
            self.ext_id
        }
        fn extension_name(&self) -> &str {
            self.ext_name.unwrap_or(self.ext_id)
        }
        fn priority(&self) -> i32 {
            self.priority
        }
        fn supports(&self, entry: &FileEntry) -> bool {
            entry.extension.eq_ignore_ascii_case(self.ext)
        }
        fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
            match self.specificity {
                Some(spec) => self.supports(entry).then_some(spec),
                None => self.supports(entry).then_some(10),
            }
        }
        fn supported_extensions(&self) -> Vec<String> {
            self.supported_exts
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        }
        fn render_preview(
            &self,
            _entry: &FileEntry,
            _window: &mut Window,
            _cx: &mut App,
        ) -> AnyElement {
            div().into_any_element()
        }
    }

    struct DefaultMethodPreview {
        id: &'static str,
        ext_id: &'static str,
        ext: &'static str,
    }
    impl PreviewViewFactory for DefaultMethodPreview {
        fn id(&self) -> &str {
            self.id
        }
        fn extension_id(&self) -> &str {
            self.ext_id
        }
        fn supports(&self, entry: &FileEntry) -> bool {
            entry.extension.eq_ignore_ascii_case(self.ext)
        }
        fn render_preview(
            &self,
            _entry: &FileEntry,
            _window: &mut Window,
            _cx: &mut App,
        ) -> AnyElement {
            div().into_any_element()
        }
    }

    struct DummyWindow(&'static str, &'static str);
    impl WindowSlotFactory for DummyWindow {
        fn command_id(&self) -> &str {
            self.0
        }
        fn extension_id(&self) -> &str {
            self.1
        }
        fn open(&self, _payload: Option<&str>, _cx: &mut App) -> Result<()> {
            Ok(())
        }
    }

    fn pdf_entry() -> FileEntry {
        FileEntry {
            id: 1,
            name: "doc.pdf".into(),
            path: "C:\\doc.pdf".into(),
            parent_dir: "C:\\".into(),
            extension: "pdf".into(),
            category: FileCategory::Document,
            size_bytes: 128,
            modified_ts: 0,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn registry_enforces_uniqueness_priority_active_filter_and_removal() {
        let mut reg = UiContributionRegistry::new();
        reg.register_settings_panel(Arc::new(DummySettings("official.pdf")))
            .unwrap();
        assert!(matches!(
            reg.register_settings_panel(Arc::new(DummySettings("official.pdf"))),
            Err(NianovaError::AlreadyRegistered(_))
        ));

        reg.register_preview_view(Arc::new(DummyPreview {
            id: "official.pdf.basic",
            ext_id: "official.pdf",
            ext_name: Some("PDF"),
            priority: 1,
            ext: "pdf",
            specificity: None,
            supported_exts: &["pdf"],
        }))
        .unwrap();
        reg.register_preview_view(Arc::new(DummyPreview {
            id: "third.pdf.rich",
            ext_id: "third.pdf",
            ext_name: None,
            priority: 10,
            ext: "pdf",
            specificity: None,
            supported_exts: &["pdf"],
        }))
        .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow("official.pdf.open", "official.pdf")))
            .unwrap();

        let entry = pdf_entry();
        assert_eq!(
            reg.preview_view_for(&entry, |_| true).unwrap().id(),
            "third.pdf.rich"
        );
        // Inactive higher-priority plugin yields cleanly to active lower-priority plugin.
        assert_eq!(
            reg.preview_view_for(&entry, |id| id == "official.pdf")
                .unwrap()
                .id(),
            "official.pdf.basic"
        );
        assert!(reg.settings_panel_for("official.pdf").is_some());
        assert!(reg.window_factory_for("official.pdf.open").is_some());

        reg.remove_by_extension("official.pdf");
        assert!(reg.settings_panel_for("official.pdf").is_none());
        assert!(reg.window_factory_for("official.pdf.open").is_none());
        assert_eq!(
            reg.preview_view_for(&entry, |_| true).unwrap().id(),
            "third.pdf.rich"
        );
    }

    #[test]
    fn window_commands_for_returns_sorted_owner_commands() {
        let mut reg = UiContributionRegistry::new();
        reg.register_window_factory(Arc::new(DummyWindow(
            "official.capture.pin",
            "official.capture",
        )))
        .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow(
            "official.capture.area",
            "official.capture",
        )))
        .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow(
            "official.notes.panel",
            "official.notes",
        )))
        .unwrap();

        assert_eq!(
            reg.window_commands_for("official.capture"),
            vec![
                "official.capture.area".to_owned(),
                "official.capture.pin".to_owned(),
            ]
        );
        assert_eq!(
            reg.window_commands_for("official.notes"),
            vec!["official.notes.panel".to_owned()]
        );
        assert!(reg.window_commands_for("official.unknown").is_empty());

        reg.remove_by_extension("official.capture");
        assert!(reg.window_commands_for("official.capture").is_empty());
    }

    #[test]
    fn window_factories_for_and_all_window_factories_are_sorted() {
        let mut reg = UiContributionRegistry::new();
        reg.register_window_factory(Arc::new(DummyWindow("zeta.tool.panel", "zeta.tool")))
            .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow("alpha.tool.pin", "alpha.tool")))
            .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow("alpha.tool.area", "alpha.tool")))
            .unwrap();

        let alpha_ids: Vec<String> = reg
            .window_factories_for("alpha.tool")
            .into_iter()
            .map(|f| f.command_id().to_owned())
            .collect();
        assert_eq!(
            alpha_ids,
            vec!["alpha.tool.area".to_owned(), "alpha.tool.pin".to_owned(),]
        );
        assert!(reg.window_factories_for("missing.tool").is_empty());

        let all_ids: Vec<String> = reg
            .all_window_factories()
            .into_iter()
            .map(|f| f.command_id().to_owned())
            .collect();
        assert_eq!(
            all_ids,
            vec![
                "alpha.tool.area".to_owned(),
                "alpha.tool.pin".to_owned(),
                "zeta.tool.panel".to_owned(),
            ]
        );

        reg.remove_by_extension("alpha.tool");
        assert!(reg.window_factories_for("alpha.tool").is_empty());
        let remaining_ids: Vec<String> = reg
            .all_window_factories()
            .into_iter()
            .map(|f| f.command_id().to_owned())
            .collect();
        assert_eq!(remaining_ids, vec!["zeta.tool.panel".to_owned()]);
    }

    #[test]
    fn window_anchor_and_default_methods_compile() {
        struct DummyActions(Option<WindowAnchorRect>);
        impl HostWindowActions for DummyActions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                self.0
            }
        }

        let rect = WindowAnchorRect {
            x: 10.0,
            y: 20.0,
            w: 1280.0,
            h: 720.0,
            dpi: 144,
        };
        let actions: Arc<dyn HostWindowActions> = Arc::new(DummyActions(Some(rect)));
        assert_eq!(actions.active_monitor_bounds(), Some(rect));

        // Verify default methods remain callable on minimal WindowSlotFactory and
        // HostWindowActions implementations without overriding them.
        fn _assert_defaults(
            factory: &dyn WindowSlotFactory,
            actions: &dyn HostWindowActions,
            rect: &WindowAnchorRect,
            ctx: &WindowSlotContext,
            window: &Window,
            cx: &mut App,
        ) {
            let _ = factory.open_with_context(None, ctx, cx);
            factory.close_window(cx);
            actions.force_foreground_window(window, cx);
            let _ = actions.display_id_for_rect(rect, cx);
        }

        let _ = WindowSlotContext::new;
        let _ = WindowSlotContext::with_hotkey_hint;
        let _ = WindowSlotContext::hotkey_hint;
    }

    #[test]
    fn preview_view_lookup_info_and_specificity_matching() {
        let mut reg = UiContributionRegistry::new();
        reg.register_preview_view(Arc::new(DefaultMethodPreview {
            id: "alpha.pdf.default",
            ext_id: "alpha.pdf",
            ext: "pdf",
        }))
        .unwrap();
        reg.register_preview_view(Arc::new(DummyPreview {
            id: "beta.pdf.generic",
            ext_id: "beta.pdf",
            ext_name: Some("Beta Reader"),
            priority: 100,
            ext: "pdf",
            specificity: Some(5),
            supported_exts: &["pdf", "xps"],
        }))
        .unwrap();
        reg.register_preview_view(Arc::new(DummyPreview {
            id: "gamma.pdf.exact",
            ext_id: "gamma.pdf",
            ext_name: Some("Gamma PDF"),
            priority: 2,
            ext: "pdf",
            specificity: Some(20),
            supported_exts: &["pdf"],
        }))
        .unwrap();
        reg.register_preview_view(Arc::new(DummyPreview {
            id: "delta.pdf.exact_high",
            ext_id: "delta.pdf",
            ext_name: Some("Delta PDF"),
            priority: 2,
            ext: "pdf",
            specificity: Some(20),
            supported_exts: &["pdf"],
        }))
        .unwrap();

        assert_eq!(
            reg.preview_view_by_id("gamma.pdf.exact")
                .unwrap()
                .extension_name(),
            "Gamma PDF"
        );
        assert!(reg.preview_view_by_id("missing.view").is_none());

        let infos = reg.preview_views_info(|id| id != "beta.pdf");
        let info_ids: Vec<&str> = infos.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            info_ids,
            vec![
                "delta.pdf.exact_high",
                "gamma.pdf.exact",
                "alpha.pdf.default"
            ]
        );
        let default_info = infos.iter().find(|i| i.id == "alpha.pdf.default").unwrap();
        assert_eq!(default_info.extension_name, "alpha.pdf");
        assert!(default_info.supported_extensions.is_empty());

        let entry = pdf_entry();
        let matches = reg.matching_preview_views(&entry, |_| true);
        let match_summary: Vec<(&str, u8)> = matches
            .iter()
            .map(|(info, spec)| (info.id.as_str(), *spec))
            .collect();
        assert_eq!(
            match_summary,
            vec![
                ("delta.pdf.exact_high", 20),
                ("gamma.pdf.exact", 20),
                ("alpha.pdf.default", 10),
                ("beta.pdf.generic", 5),
            ]
        );
        assert_eq!(
            reg.preview_view_for(&entry, |_| true).unwrap().id(),
            matches[0].0.id
        );

        let filtered =
            reg.matching_preview_views(&entry, |id| id != "delta.pdf" && id != "gamma.pdf");
        assert_eq!(filtered[0].0.id, "alpha.pdf.default");
        assert_eq!(filtered[0].1, 10);

        reg.remove_by_extension("gamma.pdf");
        assert!(reg.preview_view_by_id("gamma.pdf.exact").is_none());
    }
}
