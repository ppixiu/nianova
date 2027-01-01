//! Single registration point for all built-in Nianova modules and extensions.
//!
//! Adding a new official feature or extension follows the 4-step SOP from
//! `docs/architecture.md` §3.4:
//! 1. Create an independent crate under `crates/extensions/nianova-ext-<name>/`
//!    depending only on `nianova-ext-sdk` (plus pure domain crates).
//! 2. Define its `ExtensionManifest` (`id`, SemVer `version`, `api_version`,
//!    `kind`, `permissions`) and declare contributions inside `activate()`.
//! 3. Add exactly **one** registration line in [`register_builtin_extensions`]
//!    below — zero edits to `nianova-ui`.
//! 4. Run the host contract tests (enable/disable/re-enable idempotency, cleanup
//!    on disable, hotkey conflict checks, and dependency boundary verification).

use std::sync::Arc;

use nianova_core::{CoreCommandCallback, CoreExtension, ExtensionManager};
use nianova_ext_capture::{
    CMD_CAPTURE_PIN, CMD_CAPTURE_PIN_IMAGE, CMD_CAPTURE_START, CaptureExtension,
    ui::{CaptureSettingsPanel, CaptureWindowFactory, CaptureWindows},
};
use nianova_ext_sdk::Result;
use nianova_ui_sdk::UiContributionRegistry;

/// Registers all built-in domain modules and optional UI contributions.
pub fn register_builtin_extensions(
    manager: &mut ExtensionManager,
    ui_registry: &mut UiContributionRegistry,
    core_callback: CoreCommandCallback,
) -> Result<()> {
    manager.register(Box::new(CoreExtension::with_handler(core_callback)))?;
    manager.register(Box::new(nianova_ext_calc::CalcExtension::new()))?;
    manager.register(Box::new(nianova_ext_preview::PreviewExtension::new()))?;
    manager.register(Box::new(
        nianova_ext_context_menu::ContextMenuExtension::new(),
    ))?;

    let clipboard_ext = nianova_ext_clipboard::ClipboardExtension::new();
    let clipboard_svc = clipboard_ext.service();
    manager.register(Box::new(clipboard_ext))?;

    ui_registry
        .register_settings_panel(Arc::new(nianova_ext_calc::ui::CalcSettingsPanel::new()))?;
    ui_registry.register_settings_panel(Arc::new(
        nianova_ext_preview::ui::PreviewSettingsPanel::new(),
    ))?;
    ui_registry.register_window_factory(Arc::new(
        nianova_ext_clipboard::ui::ClipboardWindowFactory::new(Arc::clone(&clipboard_svc)),
    ))?;
    ui_registry.register_settings_panel(Arc::new(
        nianova_ext_clipboard::ui::ClipboardSettingsPanel::new(clipboard_svc),
    ))?;
    manager.register(Box::new(
        nianova_ext_win_settings::WinSettingsExtension::new(),
    ))?;
    let web_search = nianova_ext_web_search::WebSearchExtension::new();
    let web_search_svc = web_search.service();
    manager.register(Box::new(web_search))?;
    ui_registry.register_settings_panel(Arc::new(
        nianova_ext_web_search::ui::WebSearchSettingsPanel::new(web_search_svc),
    ))?;
    let capture = CaptureExtension::new();
    let capture_windows = CaptureWindows::new(capture.service());
    ui_registry.register_settings_panel(Arc::new(CaptureSettingsPanel::new(capture.service())))?;
    manager.register(Box::new(capture))?;
    for command in [CMD_CAPTURE_START, CMD_CAPTURE_PIN, CMD_CAPTURE_PIN_IMAGE] {
        ui_registry.register_window_factory(Arc::new(CaptureWindowFactory::new(
            command,
            Arc::clone(&capture_windows),
        )))?;
    }
    Ok(())
}
