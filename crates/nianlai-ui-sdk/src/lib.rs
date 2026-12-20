//! UI contribution contracts allowing plugins to supply custom settings panels,
//! interactive preview widgets, and standalone windows without coupling to `nianlai-ui`.
//!
//! `nianlai-ext-sdk` remains strictly zero-UI-dependency; plugins that need custom GPUI views
//! depend on this crate behind an optional Cargo feature (e.g. `ui-gpui`) and reuse
//! [`design`] (`nianlai-design`) so all screens stay visually unified across all 6 Material 3 themes.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui_kit::{AnyElement, App, Window};
pub use nianlai_design as design;
use nianlai_ext_sdk::{
    ExtensionStorage, FileEntry, HostClipboard, HostNotifier, NianlaiError, Result,
    validate_namespaced_id,
};

/// Callback notifying the host that a plugin updated its own persisted settings.
pub type SettingsChangedCallback = Arc<dyn Fn(&mut App) + Send + Sync>;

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
    fn render_preview(
        &self,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

/// Plugin-owned standalone window launcher bound to a command ID.
///
/// Used by plugins that manage dedicated surfaces (e.g. clipboard panel, screenshot
/// overlay, pinned windows) without adding view code to `nianlai-ui`.
pub trait WindowSlotFactory: Send + Sync {
    fn command_id(&self) -> &str;
    fn extension_id(&self) -> &str;
    fn open(&self, payload: Option<&str>, cx: &mut App) -> Result<()>;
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

    pub fn register_settings_panel(&mut self, factory: Arc<dyn SettingsPanelFactory>) -> Result<()> {
        let ext_id = factory.extension_id().to_owned();
        validate_namespaced_id(&ext_id)?;
        if self.settings_panels.contains_key(&ext_id) {
            return Err(NianlaiError::AlreadyRegistered(format!(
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
            return Err(NianlaiError::AlreadyRegistered(format!(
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
            return Err(NianlaiError::AlreadyRegistered(format!(
                "window factory {cmd_id}"
            )));
        }
        self.window_factories.insert(cmd_id, factory);
        Ok(())
    }

    /// Removes all UI contributions owned by `ext_id`.
    pub fn remove_by_extension(&mut self, ext_id: &str) {
        self.settings_panels.remove(ext_id);
        self.preview_views
            .retain(|_, f| f.extension_id() != ext_id);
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
}

#[cfg(test)]
mod tests {
    use gpui_kit::{IntoElement as _, div};
    use nianlai_ext_sdk::FileCategory;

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
            self.supported_exts.iter().map(|s| (*s).to_owned()).collect()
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
            Err(NianlaiError::AlreadyRegistered(_))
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
        reg.register_window_factory(Arc::new(DummyWindow("official.capture.pin", "official.capture")))
            .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow("official.capture.area", "official.capture")))
            .unwrap();
        reg.register_window_factory(Arc::new(DummyWindow("official.clip.panel", "official.clipboard")))
            .unwrap();

        assert_eq!(
            reg.window_commands_for("official.capture"),
            vec![
                "official.capture.area".to_owned(),
                "official.capture.pin".to_owned(),
            ]
        );
        assert_eq!(
            reg.window_commands_for("official.clipboard"),
            vec!["official.clip.panel".to_owned()]
        );
        assert!(reg.window_commands_for("official.unknown").is_empty());

        reg.remove_by_extension("official.capture");
        assert!(reg.window_commands_for("official.capture").is_empty());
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
            reg.preview_view_by_id("gamma.pdf.exact").unwrap().extension_name(),
            "Gamma PDF"
        );
        assert!(reg.preview_view_by_id("missing.view").is_none());

        let infos = reg.preview_views_info(|id| id != "beta.pdf");
        let info_ids: Vec<&str> = infos.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            info_ids,
            vec!["delta.pdf.exact_high", "gamma.pdf.exact", "alpha.pdf.default"]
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

        let filtered = reg.matching_preview_views(&entry, |id| id != "delta.pdf" && id != "gamma.pdf");
        assert_eq!(filtered[0].0.id, "alpha.pdf.default");
        assert_eq!(filtered[0].1, 10);

        reg.remove_by_extension("gamma.pdf");
        assert!(reg.preview_view_by_id("gamma.pdf.exact").is_none());
    }
}
