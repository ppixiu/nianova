use crate::*;
use serde_json::Value;

#[test]
fn select_display_id_matches_target_monitor_and_handles_overlap() {
    use gpui_kit::{Bounds, point, px, size};
    use runtime::select_display_id;

    let make_bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
        origin: point(px(x), px(y)),
        size: size(px(w), px(h)),
    };

    let d1 = (
        1u32,
        make_bounds(0.0, 0.0, 1920.0, 1040.0),
        make_bounds(0.0, 0.0, 1920.0, 1080.0),
    );
    let d2 = (
        2u32,
        make_bounds(1920.0, 0.0, 1920.0, 1040.0),
        make_bounds(1920.0, 0.0, 1920.0, 1080.0),
    );
    assert_eq!(
        select_display_id(&[d1, d2], make_bounds(100.0, 100.0, 600.0, 400.0)),
        Some(1)
    );
    assert_eq!(
        select_display_id(&[d1, d2], make_bounds(2200.0, 100.0, 600.0, 400.0)),
        Some(2)
    );

    // Overlapping mixed-DPI logical ranges pick the display with the closer center.
    let m1 = (
        10u32,
        make_bounds(0.0, 0.0, 1920.0, 1040.0),
        make_bounds(0.0, 0.0, 1920.0, 1080.0),
    );
    let m2 = (
        20u32,
        make_bounds(1280.0, 0.0, 1280.0, 680.0),
        make_bounds(1280.0, 0.0, 1280.0, 720.0),
    );
    assert_eq!(
        select_display_id(&[m1, m2], make_bounds(1550.0, 200.0, 400.0, 200.0)),
        Some(20)
    );
    assert_eq!(
        select_display_id(&[m1, m2], make_bounds(700.0, 200.0, 400.0, 200.0)),
        Some(10)
    );

    // Outside all bounds picks closest display center; empty returns None.
    assert_eq!(
        select_display_id(&[d1, d2], make_bounds(5000.0, 200.0, 400.0, 200.0)),
        Some(2)
    );
    assert_eq!(
        select_display_id::<u32>(&[], make_bounds(0.0, 0.0, 400.0, 200.0)),
        None
    );
}

#[test]
fn build_font_options_orders_default_preferred_and_dedupes() {
    use settings_window::{SYSTEM_FONT_LABEL, build_font_options};

    let installed = vec![
        "".to_owned(),
        "   ".to_owned(),
        ".SystemUIFont".to_owned(),
        ".PingFang SC".to_owned(),
        "Zebra Sans".to_owned(),
        "arial".to_owned(),
        "Arial".to_owned(),
        "Segoe UI".to_owned(),
        "microsoft yahei ui".to_owned(),
        "Microsoft YaHei UI".to_owned(),
        "Consolas".to_owned(),
        "PingFang SC".to_owned(),
        SYSTEM_FONT_LABEL.to_owned(),
    ];

    let opts: Vec<String> = build_font_options(installed)
        .into_iter()
        .map(|s| s.to_string())
        .collect();

    assert_eq!(
        opts,
        vec![
            SYSTEM_FONT_LABEL,
            "microsoft yahei ui",
            "PingFang SC",
            "Segoe UI",
            "arial",
            "Consolas",
            "Zebra Sans",
        ]
    );
}

#[test]
fn settings_tabs_match_six_tab_order_and_labels() {
    let tabs = SettingsTab::all();
    assert_eq!(
        tabs,
        &[
            SettingsTab::General,
            SettingsTab::Indexing,
            SettingsTab::Features,
            SettingsTab::Appearance,
            SettingsTab::Plugins,
            SettingsTab::About,
        ]
    );
    let labels: Vec<&str> = tabs.iter().map(SettingsTab::label).collect();
    assert_eq!(labels, vec!["通用", "索引", "功能", "外观", "插件", "关于"]);
}

#[test]
fn window_slot_context_and_platform_actions_smoke() {
    use nianlai_ext_sdk::{BlobRef, ExtBlobBucket, ExtensionStorage, NianlaiError};
    use nianlai_ui_sdk::{ExtensionUiContext, HostWindowActions, WindowSlotContext};
    use runtime::PlatformHostWindowActions;
    use std::sync::Arc;

    struct StubStorage;
    impl ExtensionStorage for StubStorage {
        fn get_setting_json(&self, _key: &str) -> nianlai_ext_sdk::Result<Option<Value>> {
            Ok(None)
        }
        fn set_setting_json(&self, _key: &str, _value: Value) -> nianlai_ext_sdk::Result<()> {
            Ok(())
        }
        fn remove_setting(&self, _key: &str) -> nianlai_ext_sdk::Result<()> {
            Ok(())
        }
        fn put_blob(
            &self,
            _bucket: ExtBlobBucket,
            _key: &str,
            _bytes: &[u8],
        ) -> nianlai_ext_sdk::Result<BlobRef> {
            Err(NianlaiError::InvalidInput("unused".into()))
        }
        fn get_blob(&self, _blob: &BlobRef) -> nianlai_ext_sdk::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn delete_blob(&self, _blob: &BlobRef) -> nianlai_ext_sdk::Result<()> {
            Ok(())
        }
    }

    let actions: Arc<dyn HostWindowActions> = Arc::new(PlatformHostWindowActions);
    if let Some(bounds) = actions.active_monitor_bounds() {
        assert!(bounds.w > 0.0);
        assert!(bounds.h > 0.0);
        assert!(bounds.dpi > 0);
    }

    let ui = ExtensionUiContext::new(
        "alpha.tool",
        Arc::new(StubStorage),
        None,
        None,
        Arc::new(|_| {}),
    );
    let ctx = WindowSlotContext::new(ui, actions, false);
    assert_eq!(ctx.ui.extension_id, "alpha.tool");
    assert!(!ctx.allow_blur_hide);
}

#[test]
fn compute_tray_popover_height_scales_and_caps_at_four_entries() {
    use tray_popover::{POPOVER_HEIGHT_DP, compute_tray_popover_height};

    assert_eq!(compute_tray_popover_height(0), POPOVER_HEIGHT_DP);
    assert_eq!(compute_tray_popover_height(1), 360.0);
    assert_eq!(compute_tray_popover_height(2), 400.0);
    assert_eq!(compute_tray_popover_height(4), 480.0);
    assert_eq!(compute_tray_popover_height(10), 480.0);
}
